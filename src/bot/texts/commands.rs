//! Plain-text descriptions for Telegram's slash menu.

use crate::tg::types::BotCommand;

pub(crate) const TEACHING: [BotCommand<'static>; 8] = [
    BotCommand {
        command: "teachall",
        description: super::COMMAND_TEACHALL,
    },
    BotCommand {
        command: "teachall_list",
        description: "群主查看共用素材，可加頁碼或關鍵字搜尋",
    },
    BotCommand {
        command: "teachall_remove",
        description: "群主撤回整份素材，請加上合併編號",
    },
    BotCommand {
        command: "teachall_help",
        description: "群主查看共用素材教學與撤回方式",
    },
    BotCommand {
        command: "teachstatus",
        description: super::COMMAND_TEACHSTATUS,
    },
    BotCommand {
        command: "teachstatus_list",
        description: "群主查看表情符號狀態規則，可加頁碼",
    },
    BotCommand {
        command: "teachstatus_remove",
        description: "群主移除表情符號狀態規則，請加上規則編號",
    },
    BotCommand {
        command: "teachstatus_emoji",
        description: "群主指定表情符號狀態，請加上自訂表情符號 ID",
    },
];

pub(crate) fn raid(review: bool) -> [BotCommand<'static>; 4] {
    [
        BotCommand {
            command: "raid",
            description: "查看突襲模式指令用法",
        },
        BotCommand {
            command: "raid_status",
            description: if review {
                "查看突襲模式開啟中的群組"
            } else {
                "查看本群突襲模式狀態"
            },
        },
        BotCommand {
            command: "raid_on",
            description: if review {
                "開啟突襲模式，請加上來源群組 ID，須手動關閉"
            } else {
                "立即開啟本群突襲模式，須手動關閉"
            },
        },
        BotCommand {
            command: "raid_off",
            description: if review {
                "關閉突襲模式，請加上來源群組 ID"
            } else {
                "立即關閉本群突襲模式"
            },
        },
    ]
}
