use crate::config::BotConfig;
use crate::pipeline::{PipelineMode, is_system_or_drive_icon, log_ts, process_and_deliver};
use serenity::all::{
    Command as DiscordCommand, CommandType, Context, CreateCommand, CreateInteractionResponse,
    CreateInteractionResponseMessage, Http, InstallationContext, Interaction, InteractionContext,
    Message, ResolvedTarget,
};
use std::sync::{Arc, RwLock};

pub const CMD_A1_PROD_TEST: &str = "🧪 成品发送至测试频道";
pub const CMD_A2_PROD_FINAL: &str = "📦 成品发送至完稿频道";
pub const CMD_B1_DRAFT_TEST: &str = "📄 原稿发送至测试频道";
pub const CMD_B2_DRAFT_FINAL: &str = "📑 原稿发送至完稿频道";
pub const CMD_C_DUAL: &str = "🚀 原稿至测试·成品至完稿";

/// 注册支持个人账号随身携带的 5 大右键菜单命令
pub async fn register_commands(http: &Http) {
    let make_cmd = |name: &'static str| {
        CreateCommand::new(name)
            .kind(CommandType::Message)
            .integration_types(vec![InstallationContext::Guild, InstallationContext::User])
            .contexts(vec![
                InteractionContext::Guild,
                InteractionContext::BotDm,
                InteractionContext::PrivateChannel,
            ])
    };

    let commands = vec![
        make_cmd(CMD_A1_PROD_TEST),
        make_cmd(CMD_A2_PROD_FINAL),
        make_cmd(CMD_B1_DRAFT_TEST),
        make_cmd(CMD_B2_DRAFT_FINAL),
        make_cmd(CMD_C_DUAL),
    ];

    if let Err(e) = DiscordCommand::set_global_commands(http, commands).await {
        log_ts(&format!("❌ 注册右键菜单命令失败: {:?}", e));
    } else {
        log_ts("✨ 已成功向 Discord 全局恢复并注册 5 大右键 APP 菜单！");
    }
}

/// 处理右键 APP 动作点击（静默应答，绝不强制滚屏）
pub async fn handle_interaction(
    ctx: &Context,
    config: &Arc<RwLock<BotConfig>>,
    interaction: Interaction,
) {
    if let Interaction::Command(command) = interaction {
        let cmd_name = command.data.name.as_str();

        let mode = match cmd_name {
            CMD_A1_PROD_TEST => PipelineMode::ProductToTest,
            CMD_A2_PROD_FINAL => PipelineMode::ProductToFinal,
            CMD_B1_DRAFT_TEST => PipelineMode::DraftToTest,
            CMD_B2_DRAFT_FINAL => PipelineMode::DraftToFinal,
            CMD_C_DUAL => PipelineMode::DualDraftAndProduct,
            _ => return,
        };

        let target_msg_opt: Option<Message> = match command.data.target() {
            Some(ResolvedTarget::Message(m)) => Some((*m).clone()),
            _ => command.data.resolved.messages.values().next().cloned(),
        };

        if let Some(target_msg) = target_msg_opt {
            log_ts(&format!(
                "🖱️ [右键菜单: {}] 目标消息 ID: {}",
                cmd_name, target_msg.id
            ));

            // 静默回执应答，随后立刻删除，保证视窗留在原地绝不滚屏
            let response = CreateInteractionResponse::Defer(
                CreateInteractionResponseMessage::new().ephemeral(true),
            );
            let _ = command.create_response(&ctx.http, response).await;
            let http_del = ctx.http.clone();
            let cmd_clone = command.clone();
            tokio::spawn(async move {
                let _ = cmd_clone.delete_response(&http_del).await;
            });

            // 提取目标消息的所有文字与附件
            let mut text_parts = Vec::new();
            let mut direct_attachments = Vec::new();

            if !target_msg.content.is_empty() {
                text_parts.push(target_msg.content.clone());
            }
            for att in &target_msg.attachments {
                direct_attachments.push((att.filename.clone(), att.url.clone()));
            }
            for embed in &target_msg.embeds {
                if embed.kind.as_deref() == Some("link") {
                    continue;
                }
                if let Some(ref img) = embed.image {
                    if !is_system_or_drive_icon(&img.url) {
                        let fname = img
                            .url
                            .split('/')
                            .last()
                            .unwrap_or("image.png")
                            .split('?')
                            .next()
                            .unwrap_or("image.png")
                            .to_string();
                        direct_attachments.push((fname, img.url.clone()));
                    }
                }
            }

            for snapshot in &target_msg.message_snapshots {
                if !snapshot.content.is_empty() {
                    text_parts.push(snapshot.content.clone());
                }
                for att in &snapshot.attachments {
                    direct_attachments.push((att.filename.clone(), att.url.clone()));
                }
            }

            let raw_text = text_parts.join("\n\n");
            let cfg_snapshot = config.read().unwrap().clone();
            let http_clone = ctx.http.clone();

            tokio::spawn(async move {
                process_and_deliver(
                    http_clone,
                    cfg_snapshot,
                    raw_text,
                    direct_attachments,
                    mode,
                    Some(&target_msg),
                )
                .await;
            });
        }
    }
}
