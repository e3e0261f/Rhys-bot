use serde::{Deserialize, Serialize};

pub const CONFIG_FILE_PATH: &str = "bot_config.json";

fn default_true() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone)]
pub struct BotConfig {
    pub target_mention: Option<String>,
    pub primary_output_id: Option<u64>, // 主完稿输出频道 (带ID设置)
    pub test_output_id: Option<u64>,    // 测试输出频道 (接收控制面板)
    pub show_panel: bool,               // 控制面板开关（默认关闭）
    pub webhook_url: Option<String>,    // 远程 Webhook 分发地址
    #[serde(default = "default_true")]
    pub clipboard_mode: bool, // 剪贴簿自动抓取开关（默认开启）
}

impl Default for BotConfig {
    fn default() -> Self {
        Self {
            target_mention: Some("<@845089536765853766>".to_string()),
            primary_output_id: None,
            test_output_id: None,
            show_panel: false,
            webhook_url: None,
            clipboard_mode: true,
        }
    }
}

impl BotConfig {
    pub fn load() -> Self {
        if let Ok(data) = std::fs::read_to_string(CONFIG_FILE_PATH) {
            serde_json::from_str(&data).unwrap_or_default()
        } else {
            Self::default()
        }
    }

    pub fn save(&self) {
        if let Ok(json_str) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(CONFIG_FILE_PATH, json_str);
        }
    }
}
