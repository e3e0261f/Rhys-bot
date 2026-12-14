use regex::Regex;
use serenity::all::CreateAttachment;
use std::sync::LazyLock;
use zhconv::{zhconv, Variant};

static CHINESE_CHAR_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u4e00-\u9fa5]").unwrap());

// 同時匹配標準雙引號 " 以及 Google 網頁常見的轉義引號 \x22 或 \"
static GDRIVE_STRICT_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:"|\\x22|\\")([a-zA-Z0-9_\-]{28,45})(?:"|\\x22|\\")[^\]]*?,\s*(?:"|\\x22|\\")([^"\\]+\.[sS][rR][tT])(?:"|\\x22|\\")"#).unwrap()
});

static GDRIVE_FALLBACK_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:"|\\x22|\\")([a-zA-Z0-9_\-]{28,45})(?:"|\\x22|\\").{0,300}?(?:"|\\x22|\\")([^"\\]+\.[sS][rR][tT])(?:"|\\x22|\\")"#).unwrap()
});

fn log_ts(msg: &str) {
    let now = chrono::Local::now().format("%H:%M:%S%.3f");
    println!("[{}] {}", now, msg);
}

pub fn extract_gdrive_folder_id(url: &str) -> &str {
    if let Some(pos) = url.find("/folders/") {
        &url[pos + 9..].split('?').next().unwrap_or("")
    } else if let Some(pos) = url.find("id=") {
        &url[pos + 3..].split('&').next().unwrap_or("")
    } else {
        url
    }
}

fn clean_file_name(name: &str) -> String {
    name.trim()
        .trim_matches('"')
        .trim_start_matches("x22")
        .trim_start_matches("\\x22")
        .to_string()
}

pub async fn fetch_and_convert_gdrive_srt(
    gdrive_url: &str,
    verify_fn: impl Fn(&str, &str) -> String,
) -> Result<
    (
        Vec<CreateAttachment>,
        Vec<String>,
        Option<String>,
        Option<String>,
    ),
    Box<dyn std::error::Error + Send + Sync>,
> {
    let folder_id = extract_gdrive_folder_id(gdrive_url);
    if folder_id.is_empty() {
        return Err("无法从链接中解析出 Google Drive Folder ID".into());
    }

    log_ts(&format!("[GDrive] 开始免密解析公开目录 ID: {}", folder_id));

    let mut client_builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36");

    // 自動讀取環境變數中的代理設定 (例如 HTTPS_PROXY=http://127.0.0.1:7890)
    if let Ok(proxy_url) = std::env::var("HTTPS_PROXY").or_else(|_| std::env::var("HTTP_PROXY")) {
        if !proxy_url.is_empty() {
            if let Ok(proxy) = reqwest::Proxy::all(&proxy_url) {
                log_ts(&format!("[GDrive] 啟用環境變數代理: {}", proxy_url));
                client_builder = client_builder.proxy(proxy);
            }
        }
    }

    // 如果你沒有設環境變數，但需要走本地代理軟體，請取消下方兩行的註解並修改端口號：
    // let proxy = reqwest::Proxy::all("http://127.0.0.1:7890")?;
    // client_builder = client_builder.proxy(proxy);

    let client = client_builder.build()?;

    let host_drive = ["drive", "google", "com"].join(".");
    let folder_web_url = format!("https://{}/drive/folders/{}", host_drive, folder_id);

    let resp = match client.get(&folder_web_url).send().await {
        Ok(r) => r,
        Err(e) => {
            log_ts(&format!("[GDrive] ❌ 請求公開目錄網路失敗: {:?}", e));
            return Err(Box::new(e));
        }
    };

    if !resp.status().is_success() {
        log_ts(&format!(
            "[GDrive] ❌ 公開目錄返回異常狀態碼: HTTP {}",
            resp.status()
        ));
        return Err(format!("Google Drive 返回異常狀態碼: {}", resp.status()).into());
    }

    let resp_bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            log_ts(&format!("[GDrive] ❌ 讀取網頁內容逾時或中斷: {:?}", e));
            return Err(Box::new(e));
        }
    };

    let html_content: String = String::from_utf8_lossy(&resp_bytes).into_owned();

    let mut detected_filenames = Vec::new();
    let mut candidate_srts = Vec::new();

    for cap in GDRIVE_STRICT_REGEX.captures_iter(&html_content) {
        let raw_id = cap[1].to_string();
        let fname = clean_file_name(&cap[2]);

        if raw_id != folder_id
            && raw_id.len() >= 28
            && !candidate_srts.iter().any(|(id, _)| id == &raw_id)
        {
            detected_filenames.push(fname.clone());
            candidate_srts.push((raw_id, fname));
        }
    }

    if candidate_srts.is_empty() {
        for cap in GDRIVE_FALLBACK_REGEX.captures_iter(&html_content) {
            let raw_id = cap[1].to_string();
            let fname = clean_file_name(&cap[2]);

            if raw_id != folder_id
                && raw_id.len() >= 28
                && !candidate_srts.iter().any(|(id, _)| id == &raw_id)
            {
                detected_filenames.push(fname.clone());
                candidate_srts.push((raw_id, fname));
            }
        }
    }

    if candidate_srts.is_empty() {
        log_ts(&format!(
            "[GDrive] ❌ 解析失敗！HTML 長度: {} bytes | 異常流量驗證: {} | 需登入: {}",
            html_content.len(),
            html_content.contains("unusual traffic"),
            html_content.contains("ServiceLogin")
        ));
        let _ = std::fs::write("debug_gdrive.html", &html_content);
        return Err("未能解析出有效的 Google Drive 字幕真实 ID".into());
    }

    log_ts(&format!("[GDrive] 锁定真实字幕清单: {:?}", candidate_srts));

    let mut result_attachments = Vec::new();
    let mut chosen_srt_name = None;
    let mut diff_summary = None;

    candidate_srts.sort_by(|(_, a), (_, b)| {
        let a_is_zh = a.to_lowercase().contains("zh") || a.to_lowercase().contains("cn");
        let b_is_zh = b.to_lowercase().contains("zh") || b.to_lowercase().contains("cn");
        b_is_zh.cmp(&a_is_zh)
    });

    for (file_id, file_name) in candidate_srts {
        let host_content = ["drive", "usercontent", "google", "com"].join(".");
        let download_url = format!(
            "https://{}/download?id={}&export=download&authuser=0",
            host_content, file_id
        );

        log_ts(&format!(
            "[GDrive] 正在拉取: {} (ID: {})",
            file_name, file_id
        ));

        let mut srt_resp = match client.get(&download_url).send().await {
            Ok(r) => r,
            Err(e) => {
                log_ts(&format!("[GDrive] 下載請求失敗 ({}): {:?}", file_name, e));
                continue;
            }
        };

        if !srt_resp.status().is_success() {
            let fallback_url = format!(
                "https://{}/uc?export=download&id={}&confirm=t",
                host_drive, file_id
            );

            srt_resp = match client.get(&fallback_url).send().await {
                Ok(r) => r,
                Err(e) => {
                    log_ts(&format!("[GDrive] 備用下載失敗 ({}): {:?}", file_name, e));
                    continue;
                }
            };
        }

        if !srt_resp.status().is_success() {
            log_ts(&format!(
                "[GDrive] 下载跳过: {} (HTTP {})",
                file_name,
                srt_resp.status()
            ));
            continue;
        }

        let bytes = match srt_resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                log_ts(&format!(
                    "[GDrive] 讀取字幕內容失敗 ({}): {:?}",
                    file_name, e
                ));
                continue;
            }
        };

        let clean_bytes = if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            &bytes[3..]
        } else {
            &bytes[..]
        };

        let raw_srt = String::from_utf8_lossy(clean_bytes).to_string();

        if !raw_srt.starts_with("<!DOCTYPE")
            && !raw_srt.contains("<html")
            && CHINESE_CHAR_REGEX.is_match(&raw_srt)
        {
            log_ts(&format!(
                "[GDrive] ✅ 命中中文字幕: {}，开始简转繁与质检",
                file_name
            ));

            let converted_srt = zhconv(&raw_srt, Variant::ZhHant);
            let check_result = verify_fn(&raw_srt, &converted_srt);
            diff_summary = Some(check_result);

            let out_name = format!("{}.txt", file_name);
            chosen_srt_name = Some(out_name.clone());

            result_attachments.push(CreateAttachment::bytes(
                converted_srt.into_bytes(),
                out_name,
            ));

            log_ts("[GDrive] 中文字幕处理完毕，立即收兵！");
            break;
        } else {
            log_ts(&format!("[GDrive] 跳过非中文字幕: {}", file_name));
        }
    }

    if result_attachments.is_empty() {
        return Err("已找到字幕文件，但未检测到包含中文字幕的内容".into());
    }

    Ok((
        result_attachments,
        detected_filenames,
        chosen_srt_name,
        diff_summary,
    ))
}
