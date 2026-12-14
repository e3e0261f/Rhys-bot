use crate::config::BotConfig;
use crate::pipeline::{log_ts, process_and_deliver, NO_SRT_RECORDS, RETRY_QUEUE};
use serenity::all::{Context, CreateEmbed, CreateMessage, Message};
use std::sync::{Arc, RwLock};

pub async fn handle_command(ctx: &Context, msg: &Message, config: &Arc<RwLock<BotConfig>>) -> bool {
    let trimmed = msg.content.trim();
    let is_dm = msg.guild_id.is_none();
    let is_known = trimmed.starts_with("!rhys");

    // 1. !rhys -> 状态查看大盘 (带异常统计)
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

        // 核心：在独立作用域内快速取数并立即释放锁，绝不带到 await 之后
        let no_srt_count = { NO_SRT_RECORDS.read().unwrap().len() };
        let retry_count = { RETRY_QUEUE.read().unwrap().len() };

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
            .field(
                "🚨 【健康与异常监控】",
                format!(
                    "• 🔄 **网络故障待重试**: {} 条 (输入 `!rhys-retry` 重新拉取)\n• 📭 **无字幕待核查**: {} 条 (输入 `!rhys-nosrt` 调阅原文/网盘清单)",
                    retry_count, no_srt_count
                ),
                false,
            )
            .field("⚙️ 【战术与显示】", format!("• **🎯 锁定打击目标**: {}\n• **🖥️ 概览控制面板**: {}", target_str, panel_str), false)
            .field(
                "📖 【战术指令速查手册】",
                "```text\n\
!rhys                       查看状态手册\n\
!rhys-nosrt                 列出所有无字幕的异常稿件清单\n\
!rhys-nosrt <编号>          调阅该条的完整原始文字与跳转链接\n\
!rhys-nosrt clear           清空已核查的无字幕记录\n\
!rhys-retry                 一键重新拉取所有网络失败的任务\n\
!rhys-retry clear           清空网络失败队列\n\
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
            .footer(serenity::all::CreateEmbedFooter::new("支持在 Discord 复制文字直连搬运 | 区分网络失败与无字幕异常"));

        let reply = CreateMessage::new().add_embed(embed);
        let _ = msg.channel_id.send_message(&ctx.http, reply).await;
        return true;
    }

    // 2. !rhys-nosrt -> 调阅无字幕档案室
    if trimmed.starts_with("!rhys-nosrt") {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() == 1 {
            // 核心修复 1：在独立作用域内生成 description 字符串，立刻释放读锁，然后再 await
            let (is_empty, desc, total_count) = {
                let records = NO_SRT_RECORDS.read().unwrap();
                if records.is_empty() {
                    (true, String::new(), 0)
                } else {
                    let mut text = String::new();
                    for r in records.iter().take(10) {
                        let jump = r.msg_jump_url.as_deref().unwrap_or("剪贴板录入");
                        let files_preview = if r.actual_files.is_empty() {
                            "网盘内无文件".to_string()
                        } else {
                            r.actual_files.join(", ")
                        };
                        text.push_str(&format!(
                            "**[#{}] 时间: {}**\n• 消息ID: `{}` | [🔗 跳转消息]({})\n• 来源网盘: {}\n• 实际文件: `{}`\n• 原文片段: *{}*...\n\n",
                            r.id,
                            r.recorded_time,
                            r.msg_id.map(|id| id.to_string()).unwrap_or_else(|| "无".to_string()),
                            jump,
                            r.drive_url,
                            files_preview,
                            r.raw_text.chars().take(40).collect::<String>()
                        ));
                    }
                    (false, text, records.len())
                }
            }; // 读锁在这里彻底 Drop！

            if is_empty {
                let _ = msg
                    .channel_id
                    .say(
                        &ctx.http,
                        "📭 **档案室空空如也！** 当前没有未检测到字幕的异常稿件。",
                    )
                    .await;
                return true;
            }

            let embed = CreateEmbed::new()
                .title(format!(
                    "📭 无字幕异常档案室 (共 {} 条待人工排查)",
                    total_count
                ))
                .color(0xe67e22)
                .description(desc)
                .footer(serenity::all::CreateEmbedFooter::new(
                    "输入 !rhys-nosrt <编号> 查全文 | !rhys-nosrt clear 清空",
                ));

            let _ = msg
                .channel_id
                .send_message(&ctx.http, CreateMessage::new().add_embed(embed))
                .await;
        } else if parts[1].eq_ignore_ascii_case("clear") {
            // 核心修复 2：在作用域内清空，然后立刻释放写锁，再 await
            {
                let mut records = NO_SRT_RECORDS.write().unwrap();
                records.clear();
            } // 写锁在这里彻底 Drop！

            let _ = msg
                .channel_id
                .say(&ctx.http, "🗑️ **已清空所有无字幕异常记录！**")
                .await;
        } else if let Ok(target_num) = parts[1].parse::<usize>() {
            // 核心修复 3：通过克隆数据脱离锁，释放后再发送消息
            let matched_item = {
                let records = NO_SRT_RECORDS.read().unwrap();
                records.iter().find(|r| r.id == target_num).cloned()
            }; // 读锁在这里彻底 Drop！

            if let Some(item) = matched_item {
                let jump = item.msg_jump_url.as_deref().unwrap_or("剪贴板录入");
                let files_str = if item.actual_files.is_empty() {
                    "无文件".to_string()
                } else {
                    item.actual_files.join("\n")
                };

                let embed = CreateEmbed::new()
                    .title(format!("📄 无字幕详情调阅 [档案 #{}]", item.id))
                    .color(0xe67e22)
                    .field(
                        "🔗 溯源链接",
                        format!("• 消息跳转: {}\n• 网盘链接: {}", jump, item.drive_url),
                        false,
                    )
                    .field(
                        "📂 网盘实际包含文件",
                        format!("```text\n{}\n```", files_str),
                        false,
                    )
                    .field(
                        "📝 完整原始文字",
                        format!("```text\n{}\n```", item.raw_text),
                        false,
                    );

                let _ = msg
                    .channel_id
                    .send_message(&ctx.http, CreateMessage::new().add_embed(embed))
                    .await;
            } else {
                let _ = msg
                    .channel_id
                    .say(
                        &ctx.http,
                        format!("⚠️ 未找到编号为 #{} 的档案记录！", target_num),
                    )
                    .await;
            }
        }
        return true;
    }

    // 3. !rhys-retry -> 一键重新拉取所有网络失败的任务
    if trimmed.starts_with("!rhys-retry") {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() == 1 {
            let tasks: Vec<_> = {
                let mut q = RETRY_QUEUE.write().unwrap();
                q.drain(..).collect()
            }; // 队列写锁在这里彻底 Drop！

            if tasks.is_empty() {
                let _ = msg
                    .channel_id
                    .say(&ctx.http, "🟢 当前没有待重试的网络失败任务！")
                    .await;
                return true;
            }

            let count = tasks.len();
            let _ = msg
                .channel_id
                .say(
                    &ctx.http,
                    format!(
                        "🚀 **一键重试启动！** 正在重新拉取并分发 {} 项网络失败任务...",
                        count
                    ),
                )
                .await;

            let http_clone = ctx.http.clone();
            let cfg_snapshot = config.read().unwrap().clone();

            tokio::spawn(async move {
                for task in tasks {
                    log_ts(&format!(
                        "🔄 正在重试任务 #{}: 来源: {:?}",
                        task.id, task.drive_url
                    ));
                    process_and_deliver(
                        http_clone.clone(),
                        cfg_snapshot.clone(),
                        task.raw_text,
                        Vec::new(),
                        task.mode,
                        None,
                    )
                    .await;
                }
            });
        } else if parts[1].eq_ignore_ascii_case("clear") {
            // 核心修复 4：清空写锁后立刻 Drop，再 await 发送消息
            {
                let mut q = RETRY_QUEUE.write().unwrap();
                q.clear();
            } // 写锁在这里彻底 Drop！

            let _ = msg
                .channel_id
                .say(&ctx.http, "🗑️ **已清空网络失败队列！**")
                .await;
        }
        return true;
    }

    // 4. !rhys-clip on / off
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

    // 5. !rhys-output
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

    // 6. !rhys-panel on / off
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

    // 7. !rhys-target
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
