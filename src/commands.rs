use crate::config::BotConfig;
use crate::pipeline::log_ts;
use serenity::all::{Context, CreateEmbed, CreateMessage, Message};
use std::sync::{Arc, RwLock};

pub async fn handle_command(ctx: &Context, msg: &Message, config: &Arc<RwLock<BotConfig>>) -> bool {
    let trimmed = msg.content.trim();
    let is_dm = msg.guild_id.is_none();
    let is_known = trimmed.starts_with("!rhys");

    // 1. !rhys -> 状态查看
    if trimmed == "!rhys" || (is_dm && !is_known) {
        let (target, p_out, t_out, panel, wh, clip) = {
            let cfg = config.read().unwrap();
            (
                cfg.target_mention.clone(),
                cfg.primary_output_id,
                cfg.test_output_id,
                cfg.show_panel,
                cfg.webhook_url.clone(),
                cfg.clipboard_mode,
            )
        };

        let p_out_str = p_out
            .map(|id| format!("<#{}> (`{}`)", id, id))
            .unwrap_or_else(|| "未设置".to_string());
        let t_out_str = t_out
            .map(|id| format!("<#{}> (`{}`)", id, id))
            .unwrap_or_else(|| "未设置 (面板将强制熔断静默)".to_string());
        let target_str = target.unwrap_or_else(|| "⚪ 未设置 (雷达静默)".to_string());
        let panel_str = if panel {
            "🟢 开启 (ON)"
        } else {
            "🔴 关闭 (OFF - 默认)"
        };
        let clip_str = if clip {
            "🟢 监听中 (复制即自动搬运)"
        } else {
            "🔴 已暂停 (OFF)"
        };
        let wh_str = wh
            .map(|u| format!("🟢 已设定 (`{}...`)", &u[..u.len().min(35)]))
            .unwrap_or_else(|| "⚪ 未设置".to_string());

        let embed = CreateEmbed::new()
            .title("🤖 Rhys 战术控制台 - 状态总览与指令指南")
            .color(0x3498db)
            .field("📋 【剪贴簿输入引擎】", format!("• **系统剪贴簿**: {}", clip_str), false)
            .field(
                "📤 【成品/输出通道】",
                format!("• **主完稿频道 (`!rhys-output <ID>`)**: {}\n• **测试输出频道 (`!rhys-output test <ID>`)**: {}\n• **📡 Webhook**: {}", p_out_str, t_out_str, wh_str),
                false,
            )
            .field("⚙️ 【战术与显示】", format!("• **🎯 锁定打击目标**: {}\n• **🖥️ 概览控制面板**: {}", target_str, panel_str), false)
            .field(
                "📖 【战术指令速查手册】",
                "```text\n\
!rhys                       查看状态手册\n\
!rhys-clip on/off           开启/暂停系统剪贴簿自动抓取\n\
!rhys-output <ID>           设置主完稿频道 (成品发送地)\n\
!rhys-output test <ID>      设置测试输出频道 (接收面板)\n\
!rhys-output webhook <url>  设置 Webhook 远程分发 (加 clear 清空)\n\
!rhys-output clear          清空所有输出频道配置\n\
!rhys-panel on/off          开启/关闭控制面板 (默认关闭)\n\
!rhys-target @ID            设定打击目标 (带参锁定，不带参取消)\n\
```",
                false,
            )
            .footer(serenity::all::CreateEmbedFooter::new("支持在 Discord 复制文字直连搬运 | 鼠标右键消息体验 5 大 APP 快捷动作"));

        let reply = CreateMessage::new().add_embed(embed);
        let _ = msg.channel_id.send_message(&ctx.http, reply).await;
        return true;
    }

    // 2. !rhys-clip on / off
    if trimmed.starts_with("!rhys-clip") {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 2 {
            let mode = !matches!(parts[1].to_lowercase().as_str(), "off" | "false" | "close");
            {
                let mut cfg = config.write().unwrap();
                cfg.clipboard_mode = mode;
                cfg.save();
            }
            let msg_text = if mode {
                "📋 **剪贴簿自动抓取已开启**！在 Discord 点击「复制文字」即刻自动搬运至完稿频道。"
            } else {
                "⏸️ **剪贴簿自动抓取已暂停**。"
            };
            let _ = msg.channel_id.say(&ctx.http, msg_text).await;
        }
        return true;
    }

    // 3. !rhys-output
    if trimmed.starts_with("!rhys-output") {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() == 1 {
            let _ = msg.channel_id.say(&ctx.http, "⚠️ 请显式指定频道 ID: `!rhys-output <ID>` (主完稿) 或 `!rhys-output test <ID>` (测试端)。").await;
        } else if parts[1].eq_ignore_ascii_case("test") {
            if parts.len() >= 3 {
                if let Ok(id) = parts[2].trim().parse::<u64>() {
                    {
                        let mut cfg = config.write().unwrap();
                        cfg.test_output_id = Some(id);
                        cfg.save();
                    }
                    log_ts(&format!("📤 测试输出频道已设定: {}", id));
                    let _ = msg
                        .channel_id
                        .say(
                            &ctx.http,
                            format!("📤 **测试输出频道已锁定！** `<#{}>`", id),
                        )
                        .await;
                }
            }
        } else if parts[1].eq_ignore_ascii_case("webhook") {
            if parts.len() == 2
                || parts[2].eq_ignore_ascii_case("clear")
                || parts[2].eq_ignore_ascii_case("off")
            {
                {
                    let mut cfg = config.write().unwrap();
                    cfg.webhook_url = None;
                    cfg.save();
                }
                let _ = msg
                    .channel_id
                    .say(&ctx.http, "🛑 **已清空 Webhook！**")
                    .await;
            } else {
                let url = parts[2].trim();
                if url.starts_with("https://discord.com/api/webhooks/")
                    || url.starts_with("https://discordapp.com/api/webhooks/")
                {
                    {
                        let mut cfg = config.write().unwrap();
                        cfg.webhook_url = Some(url.to_string());
                        cfg.save();
                    }
                    let _ = msg
                        .channel_id
                        .say(&ctx.http, "📡 **Webhook 远程分发已接通！**")
                        .await;
                }
            }
        } else if parts[1].eq_ignore_ascii_case("clear") || parts[1].eq_ignore_ascii_case("off") {
            {
                let mut cfg = config.write().unwrap();
                cfg.primary_output_id = None;
                cfg.test_output_id = None;
                cfg.save();
            }
            let _ = msg
                .channel_id
                .say(&ctx.http, "⚪ **已清空所有输出频道！**")
                .await;
        } else if let Ok(cid) = parts[1].trim().parse::<u64>() {
            {
                let mut cfg = config.write().unwrap();
                cfg.primary_output_id = Some(cid);
                cfg.save();
            }
            log_ts(&format!("📤 主完稿频道已设定: {}", cid));
            let _ = msg
                .channel_id
                .say(&ctx.http, format!("📤 **主完稿频道已锁定！** `<#{}>`", cid))
                .await;
        }
        return true;
    }

    // 4. !rhys-panel on / off
    if trimmed.starts_with("!rhys-panel") {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() >= 2 {
            let mode = !matches!(parts[1].to_lowercase().as_str(), "off" | "false" | "close");
            {
                let mut cfg = config.write().unwrap();
                cfg.show_panel = mode;
                cfg.save();
            }
            let msg_text = if mode {
                "📊 **控制面板已开启**！"
            } else {
                "🔇 **控制面板已关闭**！仅输出最终成品。"
            };
            let _ = msg.channel_id.say(&ctx.http, msg_text).await;
        }
        return true;
    }

    // 5. !rhys-target
    if trimmed.starts_with("!rhys-target") {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() == 1 {
            {
                let mut cfg = config.write().unwrap();
                cfg.target_mention = None;
                cfg.save();
            }
            let _ = msg
                .channel_id
                .say(&ctx.http, "🛑 **已取消打击目标！**")
                .await;
        } else {
            let raw = parts[1..].join(" ");
            let clean = raw.trim();
            let target = if clean.starts_with("<@") && clean.ends_with('>') {
                clean.to_string()
            } else if clean.chars().all(|c| c.is_ascii_digit()) {
                format!("<@{}>", clean)
            } else {
                clean.to_string()
            };
            {
                let mut cfg = config.write().unwrap();
                cfg.target_mention = Some(target.clone());
                cfg.save();
            }
            let _ = msg
                .channel_id
                .say(
                    &ctx.http,
                    format!("🚀 **战术坐标已锁定！**\n打击目标: {}", target),
                )
                .await;
        }
        return true;
    }

    false
}
