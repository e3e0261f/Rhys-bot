mod clipboard;
mod commands;
mod config;
mod google;
mod interactions;
mod pipeline;

use config::BotConfig;
use pipeline::log_ts;
use serenity::all::{Client, Context, EventHandler, GatewayIntents, Message, Ready};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

struct Handler {
    config: Arc<RwLock<BotConfig>>,
    ws_start_time: Instant,
    app_start_time: Instant,
    is_first_start: AtomicBool,
}

#[serenity::async_trait]
impl EventHandler for Handler {
    async fn message(&self, ctx: Context, msg: Message) {
        if msg.author.bot {
            return;
        }

        // 处理前缀指令
        let _ = commands::handle_command(&ctx, &msg, &self.config).await;
    }

    async fn interaction_create(&self, ctx: Context, interaction: serenity::all::Interaction) {
        // 处理右键 APP 菜单交互
        interactions::handle_interaction(&ctx, &self.config, interaction).await;
    }

    async fn ready(&self, ctx: Context, ready: Ready) {
        // 向 Discord 注册恢复右键 5 大 APP 菜单
        interactions::register_commands(&ctx.http).await;

        if self.is_first_start.swap(false, Ordering::SeqCst) {
            let ws_elapsed = self.ws_start_time.elapsed().as_secs_f32();
            let total_elapsed = self.app_start_time.elapsed().as_secs_f32();
            println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
            println!("🎉 Gateway 握手成功！WebSocket 长连接已建立！");
            println!(
                "⏱️  【冷启动握手用时】: {:.2} 秒 | 总耗时: {:.2} 秒",
                ws_elapsed, total_elapsed
            );
            println!(
                "🤖 机器人已成功登录: {} ({})",
                ready.user.name, ready.user.id
            );
            println!("📋 剪贴簿自动抓取 + 5 大右键 APP 战术中枢已就绪！");
            println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        } else {
            log_ts(&format!(
                "⚡ 检测到电脑休眠唤醒/网络恢复，会话已自愈重连！(Bot: {})",
                ready.user.name
            ));
        }
    }
}

#[tokio::main]
async fn main() {
    let app_start = Instant::now();
    let _ = dotenvy::from_filename("token.env");
    let _ = dotenvy::dotenv();

    let token = std::env::var("DISCORD_TOKEN")
        .expect("❌ 未找到 DISCORD_TOKEN！请确保 token.env 中包含 DISCORD_TOKEN=你的Token");

    println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    log_ts("📡 正在启动 Rhys 战术搬运中枢...");
    let ws_start = Instant::now();

    let intents = GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT;

    let handler = Handler {
        config: Arc::new(RwLock::new(BotConfig::load())),
        ws_start_time: ws_start,
        app_start_time: app_start,
        is_first_start: AtomicBool::new(true),
    };

    let shared_config = handler.config.clone();

    let mut client = Client::builder(token, intents)
        .event_handler(handler)
        .await
        .expect("创建客户端失败");

    // 启动后台系统剪贴簿监听器（复制即搬运）
    let shared_http = client.http.clone();
    tokio::spawn(async move {
        clipboard::start_clipboard_watcher(shared_http, shared_config).await;
    });

    if let Err(why) = client.start().await {
        eprintln!("客户端运行错误: {:?}", why);
    }
}
