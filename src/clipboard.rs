use crate::config::BotConfig;
use crate::pipeline::{
    log_ts, process_and_deliver, PipelineMode, CHINESE_CHAR_REGEX, GDRIVE_REGEX, MEGA_REGEX,
};
use serenity::all::Http;
use std::sync::{Arc, RwLock};
use std::time::Duration;

/// 异步调用系统底层剪贴簿（优先使用支持 Wayland 无窗口后台读取的 wl-paste）
async fn fetch_clipboard_content() -> Option<String> {
    // 1. 优先尝试 Wayland 官方特权工具 wl-paste
    if let Ok(output) = tokio::process::Command::new("wl-paste")
        .arg("--no-newline")
        .output()
        .await
    {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout).to_string();
            if !text.trim().is_empty() {
                return Some(text);
            }
        }
    }

    // 2. 尝试 X11 传统工具 xclip
    if let Ok(output) = tokio::process::Command::new("xclip")
        .args(["-selection", "clipboard", "-out"])
        .output()
        .await
    {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout).to_string();
            if !text.trim().is_empty() {
                return Some(text);
            }
        }
    }

    // 3. 回退尝试 arboard (必须在独立线程中执行，防止阻塞 tokio)
    let arboard_res =
        tokio::task::spawn_blocking(|| arboard::Clipboard::new().and_then(|mut cb| cb.get_text()))
            .await;

    if let Ok(Ok(text)) = arboard_res {
        if !text.trim().is_empty() {
            return Some(text);
        }
    }

    None
}

/// 系统剪贴簿后台监听引擎：在 Discord 复制文字即刻自动转换并发往完稿频道
pub async fn start_clipboard_watcher(http: Arc<Http>, config: Arc<RwLock<BotConfig>>) {
    // 启动探针检测
    log_ts("🔍 正在初始化剪贴簿引擎，检测系统底层接口...");
    match fetch_clipboard_content().await {
        Some(_) => log_ts("✅ 剪贴簿通道测试畅通！已成功与系统桌面环境对接。"),
        None => log_ts("💡 提示: 当前剪贴簿为空，或 Wayland 环境需要安装 wl-clipboard (可运行: nix-shell -p wl-clipboard 测试)。"),
    }

    let mut last_seen_text = fetch_clipboard_content().await.unwrap_or_default();
    log_ts("📋 剪贴簿自动抓取引擎已就绪，在 Discord 点击「复制文字」即可自动搬运！");

    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;

        let is_enabled = config.read().unwrap().clipboard_mode;
        if !is_enabled {
            if let Some(current) = fetch_clipboard_content().await {
                last_seen_text = current;
            }
            continue;
        }

        let current_text = match fetch_clipboard_content().await {
            Some(t) => t,
            None => continue,
        };

        let trimmed = current_text.trim();
        if trimmed.is_empty() || current_text == last_seen_text {
            continue;
        }

        // 记下新文本，防止循环触发
        last_seen_text = current_text.clone();

        // 忽略指令
        if trimmed.starts_with("!rhys") {
            continue;
        }

        log_ts(&format!(
            "📋 [剪贴簿感知] 捕获到剪贴板新内容变动 (共 {} 字符)...",
            trimmed.chars().count()
        ));

        let has_drive = MEGA_REGEX.is_match(trimmed) || GDRIVE_REGEX.is_match(trimmed);
        let has_chinese = CHINESE_CHAR_REGEX.is_match(trimmed);

        if !has_drive && !has_chinese {
            log_ts("📋 内容未包含汉字或网盘链接，判定为普通复制，已忽略。");
            continue;
        }

        let cfg_snapshot = config.read().unwrap().clone();
        if cfg_snapshot.primary_output_id.is_none()
            && cfg_snapshot.test_output_id.is_none()
            && cfg_snapshot.webhook_url.is_none()
        {
            log_ts("⚠️ 剪贴簿已捕获待搬运稿件，但尚未配置任何输出频道或 Webhook，已跳过！");
            continue;
        }

        let http_clone = http.clone();
        let text_payload = trimmed.to_string();

        tokio::spawn(async move {
            log_ts("🚀 [剪贴簿直达] 校验通过！正在拉取网盘资源并空投至完稿频道...");
            process_and_deliver(
                http_clone,
                cfg_snapshot,
                text_payload,
                Vec::new(),
                PipelineMode::ProductToFinal, // 复制即直接空投完稿端！
                None,
            )
            .await;
        });
    }
}
