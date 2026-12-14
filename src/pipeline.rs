use crate::config::BotConfig;
use crate::google;
use regex::Regex;
use serenity::all::{
    ChannelId, CreateAttachment, CreateEmbed, CreateMessage, ExecuteWebhook, Http, Message,
    ReactionType, Webhook,
};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Instant;
use tempfile::tempdir;
use tokio::fs;
use tokio::process::Command;
use tokio::sync::Semaphore;
use zhconv::{zhconv, Variant};

pub static CONCURRENCY_LIMITER: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(6)));

pub static MEGA_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https://mega\.nz/(?:folder|file)/[a-zA-Z0-9#\-_!]+").unwrap());

pub static GDRIVE_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"https://drive\.google\.com/(?:drive/folders/|file/d/|open\?id=)[a-zA-Z0-9_\-]+")
        .unwrap()
});

static GENERIC_URL_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https?://[^\s<>]+").unwrap());

pub static CHINESE_CHAR_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u4e00-\u9fa5]").unwrap());

static TIMESTAMP_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{2}:\d{2}:\d{2}[,\.]\d{3}\s*-->\s*\d{2}:\d{2}:\d{2}[,\.]\d{3}").unwrap()
});

pub fn log_ts(msg: &str) {
    let now = chrono::Local::now().format("%H:%M:%S%.3f");
    println!("[{}] {}", now, msg);
}

// ==========================================
// 异常与故障双轨数据结构
// ==========================================

/// 无字幕档案记录（源头缺字幕，重试无效，需人工核对）
#[derive(Debug, Clone)]
pub struct NoSrtRecord {
    pub id: usize,
    pub msg_id: Option<u64>,
    pub msg_jump_url: Option<String>,
    pub drive_url: String,
    pub raw_text: String,
    pub actual_files: Vec<String>, // 网盘里实际放了什么文件
    pub recorded_time: String,
}

/// 网络/接口故障记录（可重试）
// ✅ 在 #[derive(...)] 上方加上这一行：
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct NetworkRetryTask {
    pub id: usize,
    pub raw_text: String,
    pub drive_url: Option<String>,
    pub error_reason: String,
    pub recorded_time: String,
    pub mode: PipelineMode,
}

pub static NO_SRT_RECORDS: LazyLock<Arc<RwLock<Vec<NoSrtRecord>>>> =
    LazyLock::new(|| Arc::new(RwLock::new(Vec::new())));

pub static RETRY_QUEUE: LazyLock<Arc<RwLock<Vec<NetworkRetryTask>>>> =
    LazyLock::new(|| Arc::new(RwLock::new(Vec::new())));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineMode {
    ProductToTest,       // 动作 A1: 成品 -> 测试频道
    ProductToFinal,      // 动作 A2: 成品 -> 完稿频道
    DraftToTest,         // 动作 B1: 原稿 -> 测试频道
    DraftToFinal,        // 动作 B2: 原稿 -> 完稿频道
    DualDraftAndProduct, // 动作 C: 原稿 -> 测试频道 & 成品 -> 完稿频道
}

#[derive(Debug)]
pub enum CloudDriveType {
    Mega(String),
    GoogleDrive(String),
    Unsupported(String, String),
    None,
}

pub fn is_system_or_drive_icon(url: &str) -> bool {
    let lower = url.to_lowercase();
    lower.contains("mega.nz")
        || lower.contains("google.com/images")
        || lower.contains("gstatic.com")
        || lower.contains("drive-thirdparty")
}

pub async fn process_and_deliver(
    http: Arc<Http>,
    config: BotConfig,
    combined_raw_text: String,
    direct_attachments: Vec<(String, String)>,
    mode: PipelineMode,
    orig_msg: Option<&Message>,
) {
    let start_time = Instant::now();
    let p_out = config.primary_output_id;
    let t_out = config.test_output_id;
    let show_panel_mode = config.show_panel;
    let current_target = config.target_mention.clone();
    let webhook_opt = config.webhook_url.clone();

    log_ts(&format!("⚙️ 流水线启动 [模式: {:?}]...", mode));

    let drive_type = detect_cloud_drive(&combined_raw_text);

    let raw_text_for_draft = combined_raw_text.clone();
    let converted_raw_text = if !combined_raw_text.is_empty() {
        zhconv(&combined_raw_text, Variant::ZhHant)
    } else {
        String::new()
    };

    let product_final_text = if let Some(ref target) = current_target {
        insert_user_mention(&converted_raw_text, target)
    } else {
        converted_raw_text.clone()
    };

    let mut product_attachments = Vec::new();
    let mut draft_attachments = Vec::new();
    let mut log_detected_files: Vec<String> = Vec::new();
    let mut processed_srt_name = String::from("无");
    let mut validation_status = String::new();
    let mut drive_source_display = String::from("直接消息（无网盘）");
    let mut warning_msg: Option<String> = None;

    // 处理消息直接上传的附件
    for (filename, url) in direct_attachments {
        let lower_name = filename.to_lowercase();
        if lower_name.ends_with(".srt") {
            if let Ok(resp) = reqwest::get(&url).await {
                if let Ok(bytes) = resp.bytes().await {
                    draft_attachments
                        .push(CreateAttachment::bytes(bytes.to_vec(), filename.clone()));
                    let raw_srt = String::from_utf8_lossy(&bytes);
                    if CHINESE_CHAR_REGEX.is_match(&raw_srt) {
                        let converted_srt = zhconv(&raw_srt, Variant::ZhHant);
                        validation_status = verify_srt_diff_single_line(&raw_srt, &converted_srt);

                        let out_name = format!("{}.txt", filename);
                        processed_srt_name = out_name.clone();
                        product_attachments.push(CreateAttachment::bytes(
                            converted_srt.into_bytes(),
                            out_name,
                        ));
                    }
                }
            }
        } else {
            if let Ok(resp) = reqwest::get(&url).await {
                if let Ok(bytes) = resp.bytes().await {
                    product_attachments
                        .push(CreateAttachment::bytes(bytes.clone(), filename.clone()));
                    draft_attachments.push(CreateAttachment::bytes(bytes, filename));
                }
            }
        }
    }

    // 网盘下载与两级错误拦截判定
    match &drive_type {
        CloudDriveType::Mega(mega_url) => {
            drive_source_display = mega_url.clone();
            let _permit = CONCURRENCY_LIMITER.acquire().await.unwrap();

            match fetch_and_convert_mega_srt(mega_url).await {
                Ok((prod_files, all_files, chosen_srt, diff_res)) => {
                    log_detected_files = all_files.clone();
                    if let Some(name) = chosen_srt {
                        processed_srt_name = name;
                    }
                    if let Some(diff) = diff_res {
                        validation_status = diff;
                    }
                    for f in prod_files {
                        product_attachments.push(f);
                    }

                    // 关键检查：若下载流程成功走完，但没有命中中文字幕 -> 登记入【无字幕档案】
                    if product_attachments.is_empty() {
                        record_no_srt(orig_msg, mega_url, &combined_raw_text, all_files);
                    }
                }
                Err(e) => {
                    let err_str = format!("{:?}", e);
                    warning_msg = Some(format!("❌ MEGA 解析失败: {}", err_str));
                    // 网络/命令故障 -> 登记入【可重试网络故障池】
                    record_network_failure(
                        orig_msg,
                        Some(mega_url.clone()),
                        &combined_raw_text,
                        &err_str,
                        mode,
                    );
                }
            }
        }
        CloudDriveType::GoogleDrive(gdrive_url) => {
            drive_source_display = gdrive_url.clone();
            let _permit = CONCURRENCY_LIMITER.acquire().await.unwrap();

            match google::fetch_and_convert_gdrive_srt(gdrive_url, verify_srt_diff_single_line)
                .await
            {
                Ok((prod_files, all_files, chosen_srt, diff_res)) => {
                    log_detected_files = all_files.clone();
                    if let Some(name) = chosen_srt {
                        processed_srt_name = name;
                    }
                    if let Some(diff) = diff_res {
                        validation_status = diff;
                    }
                    for f in prod_files {
                        product_attachments.push(f);
                    }

                    if product_attachments.is_empty() {
                        record_no_srt(orig_msg, gdrive_url, &combined_raw_text, all_files);
                    }
                }
                Err(e) => {
                    let err_str = format!("{:?}", e);
                    if err_str.contains("未检测到任何 .srt")
                        || err_str.contains("未检测到包含中文字幕")
                    {
                        // 判定为无字幕内容异常
                        record_no_srt(orig_msg, gdrive_url, &combined_raw_text, Vec::new());
                    } else {
                        // 判定为网络/请求错误
                        record_network_failure(
                            orig_msg,
                            Some(gdrive_url.clone()),
                            &combined_raw_text,
                            &err_str,
                            mode,
                        );
                    }
                    warning_msg = Some(format!("❌ Google Drive 异常: {}", err_str));
                }
            }
        }
        CloudDriveType::Unsupported(drive_name, url) => {
            drive_source_display = url.clone();
            warning_msg = Some(format!(
                "⚠️ 暂不支持自动提取【{}】，字幕请手动搬运",
                drive_name
            ));
        }
        CloudDriveType::None => {
            let char_diff = combined_raw_text
                .chars()
                .zip(converted_raw_text.chars())
                .filter(|(a, b)| a != b)
                .count();
            validation_status = format!("🛡️ 纯文字校验状态（转换汉字 {} 个）", char_diff);
        }
    }

    if validation_status.is_empty() {
        validation_status = "🛡️ 质检校验状态（未检测到中文字幕，跳过校验）".to_string();
    }

    let elapsed = format!("{:.2}", start_time.elapsed().as_secs_f32());

    // 控制面板发送 (唯一定向投递至测试输出端)
    if show_panel_mode {
        if let Some(test_out_cid) = t_out {
            let target_cid = ChannelId::new(test_out_cid);

            let file_list_str = if log_detected_files.is_empty() {
                warning_msg
                    .clone()
                    .unwrap_or_else(|| "无网盘清单（纯文字直传）".to_string())
            } else if log_detected_files.len() > 5 {
                let preview: Vec<String> = log_detected_files.iter().take(5).cloned().collect();
                format!(
                    "{}\n... (共 {} 个文件)",
                    preview.join("\n"),
                    log_detected_files.len()
                )
            } else {
                log_detected_files.join("\n")
            };

            let embed_color = if warning_msg.is_some() {
                0xe67e22
            } else {
                0x3498db
            };
            let target_info = current_target.as_deref().unwrap_or("未设置");

            let mut embed = CreateEmbed::new()
                .color(embed_color)
                .field(
                    format!("`来源: {}`", drive_source_display),
                    "\u{200b}",
                    false,
                )
                .field("📄 清单明细", "\u{200b}", true)
                .field(format!("`{}`", processed_srt_name), "\u{200b}", true)
                .field(
                    format!("```text\n{}\n```", file_list_str),
                    "\u{200b}",
                    false,
                )
                .field(format!("{} 秒", elapsed), "\u{200b}", true)
                .field(format!("{}", target_info), "\u{200b}", true)
                .field("质检结论", validation_status, false);

            if let Some(warn) = warning_msg {
                embed = embed.field("🚨 警告", warn, false);
            }

            let panel_builder = CreateMessage::new().add_embed(embed);
            let _ = target_cid.send_message(&http, panel_builder).await;
            log_ts(&format!("🖥️ 控制面板已发送至测试输出端: {}", target_cid));
        } else {
            log_ts("🛡️ 未设置测试输出端，控制面板熔断静默！");
        }
    }

    // ==========================================
    // 关键防线：半成品严格拦截守卫！
    // 如果消息带有网盘链接，但未能成功提取中文字幕附件，严禁发布成品！
    // ==========================================
    let has_cloud_drive = !matches!(drive_type, CloudDriveType::None);
    if has_cloud_drive && product_attachments.is_empty() {
        log_ts(&format!(
            "🛑 [拦截未完工稿件] 消息 [{}] 带有网盘链接但中文字幕提取失败！已坚决拦截发往完稿端，登记入重试库。",
            orig_msg.map(|m| m.id.get()).unwrap_or(0)
        ));

        // 登记入重试队列（等待后续一键重拉）
        record_network_failure(
            orig_msg,
            Some(drive_source_display.clone()),
            &combined_raw_text,
            "未能成功提取中文字幕（触发半成品拦截保护）",
            mode,
        );

        // 如果配置了测试输出频道，向测试端发一条明确的告警卡片，让你知道哪篇被拦下了
        if let Some(t_id) = t_out {
            let warn_text = format!(
                "🚨 **【未完工拦截警报】**\n• 原文片段: *{}*...\n• 网盘链接: {}\n❌ **原因**: 未能提取到有效中文字幕，已拦截成品发送！\n👉 请核查网盘，或稍后输入 `!rhys-retry` 重新拉取。",
                combined_raw_text.chars().take(50).collect::<String>(),
                drive_source_display
            );
            send_payload(&http, ChannelId::new(t_id), &warn_text, Vec::new()).await;
        }

        // 彻底终止后续完稿发送！
        return;
    }

    // 分发执行
    match mode {
        PipelineMode::ProductToTest => {
            if let Some(t_id) = t_out {
                send_payload(
                    &http,
                    ChannelId::new(t_id),
                    &product_final_text,
                    product_attachments,
                )
                .await;
                log_ts("📦 [动作 A1] 成品已投递至测试输出频道");
            }
        }
        PipelineMode::ProductToFinal => {
            send_to_final_targets(
                &http,
                p_out,
                &webhook_opt,
                &product_final_text,
                product_attachments,
            )
            .await;
            log_ts("📦 成品已完成投递流程！");
        }
        PipelineMode::DraftToTest => {
            if let Some(t_id) = t_out {
                send_payload(
                    &http,
                    ChannelId::new(t_id),
                    &raw_text_for_draft,
                    draft_attachments,
                )
                .await;
                log_ts("📄 [动作 B1] 原稿已投递至测试输出频道");
            }
        }
        PipelineMode::DraftToFinal => {
            send_to_final_targets(
                &http,
                p_out,
                &webhook_opt,
                &raw_text_for_draft,
                draft_attachments,
            )
            .await;
            log_ts("📑 [动作 B2] 原稿已投递至完稿频道与 Webhook");
        }
        PipelineMode::DualDraftAndProduct => {
            if let Some(t_id) = t_out {
                send_payload(
                    &http,
                    ChannelId::new(t_id),
                    &raw_text_for_draft,
                    draft_attachments,
                )
                .await;
                log_ts("📄 [动作 C] 原稿已留底至测试频道");
            }
            send_to_final_targets(
                &http,
                p_out,
                &webhook_opt,
                &product_final_text,
                product_attachments,
            )
            .await;
            log_ts("🚀 [动作 C] 成品已同步投递至完稿端！");
        }
    }

    // 终审打标
    if let Some(msg) = orig_msg {
        let check_reaction = ReactionType::Unicode("✅".to_string());
        let _ = msg.react(&http, check_reaction).await;
    }
}

// 记录无字幕档案
fn record_no_srt(
    orig_msg: Option<&Message>,
    drive_url: &str,
    raw_text: &str,
    actual_files: Vec<String>,
) {
    let now = chrono::Local::now().format("%H:%M:%S").to_string();
    let mut records = NO_SRT_RECORDS.write().unwrap();
    let next_id = records.len() + 1;

    let msg_id = orig_msg.map(|m| m.id.get());
    let msg_jump_url = orig_msg.map(|m| m.link());

    records.push(NoSrtRecord {
        id: next_id,
        msg_id,
        msg_jump_url,
        drive_url: drive_url.to_string(),
        raw_text: raw_text.to_string(),
        actual_files,
        recorded_time: now,
    });

    log_ts(&format!(
        "📭 [无字幕入账 #{}]: 消息 [{:?}] 网盘未检出中文字幕！已记录至档案室。",
        next_id, msg_id
    ));
}

// 记录网络故障重试池
fn record_network_failure(
    _orig_msg: Option<&Message>,
    drive_url: Option<String>,
    raw_text: &str,
    error_msg: &str,
    mode: PipelineMode,
) {
    let now = chrono::Local::now().format("%H:%M:%S").to_string();
    let mut retries = RETRY_QUEUE.write().unwrap();
    let next_id = retries.len() + 1;

    retries.push(NetworkRetryTask {
        id: next_id,
        raw_text: raw_text.to_string(),
        drive_url,
        error_reason: error_msg.to_string(),
        recorded_time: now,
        mode,
    });

    log_ts(&format!(
        "🔄 [网络故障入账 #{}]: 因网络或接口中断，已登记入待重试队列！",
        next_id
    ));
}

// 辅助函数：统一发送到完稿端 (Webhook + 主完稿频道)
async fn send_to_final_targets(
    http: &Arc<Http>,
    p_out: Option<u64>,
    webhook_opt: &Option<String>,
    text: &str,
    attachments: Vec<CreateAttachment>,
) {
    if let Some(ref wh_url) = webhook_opt {
        send_webhook(http, wh_url, text, &attachments).await;
    }
    if let Some(p_id) = p_out {
        send_payload(http, ChannelId::new(p_id), text, attachments).await;
    } else {
        log_ts("⚠️ 尚未设置主完稿频道 (!rhys-output <ID>)，已跳过本地完稿投递！");
    }
}

// 辅助函数：严格定义为 4 个必要参数（消除参数数量不匹配与未使用警告）
async fn send_payload(
    http: &Arc<Http>,
    channel_id: ChannelId,
    text: &str,
    attachments: Vec<CreateAttachment>,
) {
    if text.is_empty() && attachments.is_empty() {
        return;
    }

    let mut builder = CreateMessage::new();
    if !text.is_empty() {
        builder = builder.content(text);
    }
    for att in attachments {
        builder = builder.add_file(att);
    }

    match channel_id.send_message(http, builder).await {
        Ok(_) => {
            log_ts(&format!(
                "📦 [投递成功] 成品已顺利送达频道: <#{}> (`{}`)",
                channel_id, channel_id
            ));
        }
        Err(why) => {
            log_ts(&format!(
                "❌ [投递失败] 无法发送到频道 [{}]！错误: {:?}",
                channel_id, why
            ));
        }
    }
}

async fn send_webhook(
    http: &Arc<Http>,
    wh_url: &str,
    text: &str,
    attachments: &[CreateAttachment],
) {
    if let Ok(webhook) = Webhook::from_url(http, wh_url).await {
        let mut exec = ExecuteWebhook::new();
        if !text.is_empty() {
            exec = exec.content(text);
        }
        for att in attachments {
            exec = exec.add_file(att.clone());
        }
        match webhook.execute(http, false, exec).await {
            Ok(_) => log_ts("🚀 [Webhook投递成功] 成品已同步空投至远程 Webhook！"),
            Err(why) => log_ts(&format!("❌ [Webhook投递失败]: {:?}", why)),
        }
    }
}

pub fn insert_user_mention(text: &str, mention: &str) -> String {
    let mut inserted = false;
    let mut lines = Vec::new();
    for line in text.lines() {
        lines.push(line.to_string());
        if !inserted && (MEGA_REGEX.is_match(line) || GDRIVE_REGEX.is_match(line)) {
            lines.push(mention.to_string());
            inserted = true;
        }
    }
    if !inserted && !text.trim().is_empty() {
        lines.push(mention.to_string());
    }
    lines.join("\n")
}

pub fn detect_cloud_drive(text: &str) -> CloudDriveType {
    if let Some(cap) = MEGA_REGEX.find(text) {
        return CloudDriveType::Mega(cap.as_str().to_string());
    }
    if let Some(cap) = GDRIVE_REGEX.find(text) {
        return CloudDriveType::GoogleDrive(cap.as_str().to_string());
    }
    for cap in GENERIC_URL_REGEX.find_iter(text) {
        let url = cap.as_str();
        if url.contains("dropbox.com") {
            return CloudDriveType::Unsupported("Dropbox".into(), url.into());
        }
        if url.contains("1drv.ms") || url.contains("live.com") {
            return CloudDriveType::Unsupported("OneDrive".into(), url.into());
        }
        if url.contains("baidu.com") {
            return CloudDriveType::Unsupported("百度网盘".into(), url.into());
        }
        if url.contains("pan.quark.cn") {
            return CloudDriveType::Unsupported("夸克网盘".into(), url.into());
        }
    }
    CloudDriveType::None
}

pub fn verify_srt_diff_single_line(original: &str, converted: &str) -> String {
    let orig_lines: Vec<&str> = original.lines().map(|l| l.trim_end()).collect();
    let conv_lines: Vec<&str> = converted.lines().map(|l| l.trim_end()).collect();
    if orig_lines.len() != conv_lines.len() {
        return format!(
            "🛡️ 质检校验状态（❌ 失败：行数异常！原 {} 行，现 {} 行）",
            orig_lines.len(),
            conv_lines.len()
        );
    }
    let mut timestamp_count = 0;
    let mut modified_text_lines = 0;
    for (i, (orig, conv)) in orig_lines.iter().zip(conv_lines.iter()).enumerate() {
        let line_num = i + 1;
        if TIMESTAMP_REGEX.is_match(orig) {
            timestamp_count += 1;
            if orig != conv {
                return format!(
                    "🛡️ 质检校验状态（❌ 失败：第 {} 行时间戳被篡改！）",
                    line_num
                );
            }
        } else if orig.chars().all(|c| c.is_ascii_digit()) && !orig.is_empty() {
            if orig != conv {
                return format!("🛡️ 质检校验状态（❌ 失败：第 {} 行序号异常！）", line_num);
            }
        } else if orig != conv {
            modified_text_lines += 1;
        }
    }
    format!(
        "🛡️ 质检校验状态（已核对 {} 组时间戳 100% 吻合，有效修改中文字幕 {} 行）",
        timestamp_count, modified_text_lines
    )
}

pub async fn fetch_and_convert_mega_srt(
    mega_url: &str,
) -> Result<
    (
        Vec<CreateAttachment>,
        Vec<String>,
        Option<String>,
        Option<String>,
    ),
    Box<dyn std::error::Error + Send + Sync>,
> {
    let temp_dir = tempdir()?;
    let download_path = temp_dir.path();
    let random_nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let remote_dir = format!("/import_{}", random_nonce);

    log_ts(&format!("[MEGA] 创建云端临时目录: {}", remote_dir));
    Command::new("mega-mkdir").arg(&remote_dir).status().await?;

    let import_status = Command::new("mega-import")
        .arg(mega_url)
        .arg(&remote_dir)
        .status()
        .await?;
    if !import_status.success() {
        let _ = Command::new("mega-rm")
            .arg("-rf")
            .arg(&remote_dir)
            .status()
            .await;
        return Err("mega-import 挂载失败".into());
    }

    let list_output = Command::new("mega-find").arg(&remote_dir).output().await?;
    let all_files_str = String::from_utf8_lossy(&list_output.stdout);
    let mut detected_filenames = Vec::new();
    let mut srt_remote_paths = Vec::new();

    for line in all_files_str.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            let name = trimmed.rsplit('/').next().unwrap_or(trimmed).to_string();
            detected_filenames.push(name.clone());
            if name.to_lowercase().ends_with(".srt") {
                srt_remote_paths.push(trimmed.to_string());
            }
        }
    }

    let mut product_attachments = Vec::new();
    let mut chosen_srt_name = None;
    let mut diff_summary = None;

    for remote_path in &srt_remote_paths {
        let file_name = remote_path.rsplit('/').next().unwrap_or(remote_path);
        let get_status = Command::new("mega-get")
            .arg(remote_path)
            .arg(download_path)
            .status()
            .await?;
        if !get_status.success() {
            continue;
        }

        let local_file_path = download_path.join(file_name);
        if !local_file_path.exists() {
            continue;
        }

        let bytes = fs::read(&local_file_path).await?;
        let raw_srt = String::from_utf8_lossy(&bytes);

        if CHINESE_CHAR_REGEX.is_match(&raw_srt) {
            let converted_srt = zhconv(&raw_srt, Variant::ZhHant);
            let check_result = verify_srt_diff_single_line(&raw_srt, &converted_srt);
            diff_summary = Some(check_result);

            let out_name = format!("{}.txt", file_name);
            chosen_srt_name = Some(out_name.clone());
            product_attachments.push(CreateAttachment::bytes(
                converted_srt.into_bytes(),
                out_name,
            ));
            break;
        }
    }

    let _ = Command::new("mega-rm")
        .arg("-rf")
        .arg(&remote_dir)
        .status()
        .await;
    Ok((
        product_attachments,
        detected_filenames,
        chosen_srt_name,
        diff_summary,
    ))
}
