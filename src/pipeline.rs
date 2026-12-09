use crate::config::BotConfig;
use crate::google;
use regex::Regex;
use serenity::all::{
    ChannelId, CreateAttachment, CreateEmbed, CreateMessage, ExecuteWebhook, Http, Message,
    ReactionType, Webhook,
};
use std::sync::{Arc, LazyLock};
use std::time::Instant;
use tempfile::tempdir;
use tokio::fs;
use tokio::process::Command;
use tokio::sync::Semaphore;
use zhconv::{Variant, zhconv};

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

// ✅ 改为公开（加上 pub）：
pub static CHINESE_CHAR_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u4e00-\u9fa5]").unwrap());

static TIMESTAMP_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d{2}:\d{2}:\d{2}[,\.]\d{3}\s*-->\s*\d{2}:\d{2}:\d{2}[,\.]\d{3}").unwrap()
});

pub fn log_ts(msg: &str) {
    let now = chrono::Local::now().format("%H:%M:%S%.3f");
    println!("[{}] {}", now, msg);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineMode {
    ProductToTest,       // 成品 -> 测试频道
    ProductToFinal,      // 成品 -> 完稿频道
    DraftToTest,         // 原稿 -> 测试频道
    DraftToFinal,        // 原稿 -> 完稿频道
    DualDraftAndProduct, // 原稿 -> 测试 & 成品 -> 完稿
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

/// 核心通用搬运执行器（无论是右键菜单触发、还是剪贴簿触发，统一复用）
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
    let mut drive_source_display = String::from("文本直传（无网盘）");
    let mut warning_msg: Option<String> = None;

    // 处理直接附件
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

    // 网盘抓取
    match &drive_type {
        CloudDriveType::Mega(mega_url) => {
            drive_source_display = mega_url.clone();
            let _permit = CONCURRENCY_LIMITER.acquire().await.unwrap();
            match fetch_and_convert_mega_srt(mega_url).await {
                Ok((prod_files, all_files, chosen_srt, diff_res)) => {
                    log_detected_files = all_files;
                    if let Some(name) = chosen_srt {
                        processed_srt_name = name;
                    }
                    if let Some(diff) = diff_res {
                        validation_status = diff;
                    }
                    for f in prod_files {
                        product_attachments.push(f);
                    }
                }
                Err(e) => warning_msg = Some(format!("❌ MEGA 解析失败: {:?}", e)),
            }
        }
        CloudDriveType::GoogleDrive(gdrive_url) => {
            drive_source_display = gdrive_url.clone();
            let _permit = CONCURRENCY_LIMITER.acquire().await.unwrap();
            match google::fetch_and_convert_gdrive_srt(gdrive_url, verify_srt_diff_single_line)
                .await
            {
                Ok((prod_files, all_files, chosen_srt, diff_res)) => {
                    log_detected_files = all_files;
                    if let Some(name) = chosen_srt {
                        processed_srt_name = name;
                    }
                    if let Some(diff) = diff_res {
                        validation_status = diff;
                    }
                    for f in prod_files {
                        product_attachments.push(f);
                    }
                }
                Err(e) => warning_msg = Some(format!("❌ Google Drive 异常: {:?}", e)),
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

    // 控制面板发送（仅限测试输出端）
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
        }
    }

    // 分发投递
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
            log_ts("📦 成品已成功投递至完稿频道与 Webhook！");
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
    }
}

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
    let _ = channel_id.send_message(http, builder).await;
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
        let _ = webhook.execute(http, false, exec).await;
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
