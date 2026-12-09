use regex::Regex;
use serenity::all::CreateAttachment;
use std::sync::LazyLock;
use zhconv::{zhconv, Variant};

static CHINESE_CHAR_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\u4e00-\u9fa5]").unwrap());

static GDRIVE_STRICT_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\["([a-zA-Z0-9_\-]{28,45})"[^\]]*?,\s*"([^"]+\.[sS][rR][tT])""#).unwrap()
});

static GDRIVE_FALLBACK_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""([a-zA-Z0-9_\-]{33})".*?([a-zA-Z0-9_\-]+\.[sS][rR][tT])"#).unwrap()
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

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
        .build()?;

    let folder_web_url = format!("https://drive.google.com/drive/folders/{}", folder_id);
    let resp = client.get(&folder_web_url).send().await?;
    let resp_bytes = resp.bytes().await?;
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
        let download_url = format!(
            "https://drive.usercontent.google.com/download?id={}&export=download&authuser=0",
            file_id
        );
        log_ts(&format!(
            "[GDrive] 正在拉取: {} (ID: {})",
            file_name, file_id
        ));

        let mut srt_resp = client.get(&download_url).send().await?;

        if !srt_resp.status().is_success() {
            let fallback_url = format!(
                "https://drive.google.com/uc?export=download&id={}&confirm=t",
                file_id
            );
            srt_resp = client.get(&fallback_url).send().await?;
        }

        if !srt_resp.status().is_success() {
            log_ts(&format!(
                "[GDrive] 下载跳过: {} (HTTP {})",
                file_name,
                srt_resp.status()
            ));
            continue;
        }

        let bytes = srt_resp.bytes().await?;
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
