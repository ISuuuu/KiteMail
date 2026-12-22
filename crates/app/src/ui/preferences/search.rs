//! 偏好设置全局关键词索引与匹配排序（对齐 Linux 版 `search.rs`）。

use crate::ui::preferences::PrefTab;

/// 单条可检索设置项索引记录。
#[derive(Clone, Copy, Debug)]
pub(crate) struct PrefSearchItem {
    pub(crate) tab: PrefTab,
    pub(crate) row_id: &'static str,
    pub(crate) title: &'static str,
    pub(crate) subtitle: &'static str,
    pub(crate) keywords: &'static str,
}

/// 静态设置项目录：覆盖全部 22 个分页下的真实设置项。
pub(crate) const SEARCH_ITEMS: &[PrefSearchItem] = &[
    // ---- 账号：邮箱账号 ----
    PrefSearchItem {
        tab: PrefTab::MailAccounts,
        row_id: "pref-accounts-card",
        title: "邮箱账号管理与添加",
        subtitle: "QQ/163/126/企业邮/Gmail/Outlook/POP3/JMAP 等服务商、账号昵称/强调色/头像、推送覆盖、统一收件箱与拖拽排序",
        keywords: "account mail provider imap pop3 jmap smtp oauth outlook qq 163 126 exmail aliyun gmail icloud yahoo proton fastmail stalwart aol zoho gmx yandex nickname label color emoji avatar unified push reorder 邮箱 账号 服务商 网易 腾讯企业邮 阿里企业邮 登录 密码 签名 昵称 颜色 强调色 头像 推送 排序 统一收件箱",
    },
    // ---- 常规 ----
    PrefSearchItem {
        tab: PrefTab::General,
        row_id: "pref-ui-language",
        title: "界面语言",
        subtitle: "切换跟随系统、简体中文或 English",
        keywords: "language locale i18n english chinese zh-cn en-us system 语言 界面语言 英文 中文 跟随系统",
    },
    PrefSearchItem {
        tab: PrefTab::General,
        row_id: "pref-page-size",
        title: "单页加载邮件数量",
        subtitle: "每次分页拉取与渲染的邮件条数",
        keywords: "page size pagination 50 100 200 分页 每页 邮件数量",
    },
    PrefSearchItem {
        tab: PrefTab::General,
        row_id: "pref-auto-sync",
        title: "自动后台同步间隔",
        subtitle: "每隔指定分钟检查新邮件，设为「仅手动」则关闭定时拉取",
        keywords: "sync interval auto refresh 同步 间隔 自动 刷新 分钟",
    },
    PrefSearchItem {
        tab: PrefTab::General,
        row_id: "pref-push-enabled",
        title: "实时邮件推送（IDLE）",
        subtitle: "保持 IMAP IDLE 长连接实时感知新邮件到达",
        keywords: "push idle realtime notification 推送 实时 新邮件",
    },
    PrefSearchItem {
        tab: PrefTab::General,
        row_id: "pref-desktop-notifications",
        title: "新邮件桌面通知",
        subtitle: "后台同步发现新未读邮件时弹出 Windows 托盘通知",
        keywords: "desktop notification toast alert 桌面 通知 提醒",
    },
    PrefSearchItem {
        tab: PrefTab::General,
        row_id: "pref-notification-content",
        title: "在通知中显示发件人与主题",
        subtitle: "关闭后仅提示未读封数，隐藏邮件隐私摘要",
        keywords: "notification preview sender subject content 通知 内容 隐私 摘要",
    },
    // ---- 外观 ----
    PrefSearchItem {
        tab: PrefTab::Appearance,
        row_id: "pref-dark-mode",
        title: "明暗外观模式",
        subtitle: "跟随系统或强制使用浅色 / 深色界面",
        keywords: "theme dark light system appearance 深色 浅色 暗黑 跟随系统",
    },
    PrefSearchItem {
        tab: PrefTab::Appearance,
        row_id: "pref-theme-gallery",
        title: "主题配色画廊",
        subtitle: "经典蓝、子夜、海潮、玫瑰、大地、森林",
        keywords: "color palette accent default midnight tidal rose earth forest 主题 配色",
    },
    PrefSearchItem {
        tab: PrefTab::Appearance,
        row_id: "pref-app-icon",
        title: "应用图标",
        subtitle: "选择应用窗口、任务栏与系统托盘图标样式（经典默认、深海夜色、翡翠青、暖琥珀）",
        keywords: "app icon taskbar tray dock variant default midnight emerald amber 应用 图标 任务栏 托盘 变体",
    },
    PrefSearchItem {
        tab: PrefTab::Appearance,
        row_id: "pref-ui-text-scale",
        title: "界面字体缩放",
        subtitle: "调整全窗口排版基准字号（90% ~ 150%）",
        keywords: "text scale font size ui zoom rem 字体 缩放 界面 字号",
    },
    PrefSearchItem {
        tab: PrefTab::Appearance,
        row_id: "pref-settings-open-accounts",
        title: "打开偏好设置时优先显示「邮箱账号」",
        subtitle: "新建快捷入口时直接定位至账号管理页",
        keywords: "settings default tab accounts 设置 启动页 邮箱账号",
    },
    PrefSearchItem {
        tab: PrefTab::Appearance,
        row_id: "pref-reader-fold-right",
        title: "始终折叠阅读器右侧工具栏",
        subtitle: "把标记未读、查看原文、另存 EML 等按钮收敛到菜单中",
        keywords: "reader toolbar fold overflow 更多 工具栏 折叠",
    },
    // ---- 专注模式 ----
    PrefSearchItem {
        tab: PrefTab::FocusMode,
        row_id: "pref-focus-enabled",
        title: "启用专注模式",
        subtitle: "一键切换极简聚焦界面（Ctrl+Shift+F），减少视觉干扰",
        keywords: "focus mode enable toggle shortcut 专注 模式 开关 启用",
    },
    PrefSearchItem {
        tab: PrefTab::FocusMode,
        row_id: "pref-focus-start",
        title: "启动时进入专注模式",
        subtitle: "打开 KiteMail 时自动启用专注模式（Ctrl+Shift+F）",
        keywords: "focus mode startup distraction free 专注 模式 启动",
    },
    PrefSearchItem {
        tab: PrefTab::FocusMode,
        row_id: "pref-focus-hide-sidebar",
        title: "专注模式下隐藏侧边栏",
        subtitle: "关闭后专注模式仍保留左侧导航栏",
        keywords: "focus hide sidebar navigation 专注 隐藏 侧边栏",
    },
    PrefSearchItem {
        tab: PrefTab::FocusMode,
        row_id: "pref-focus-hide-list",
        title: "专注模式下隐藏邮件列表",
        subtitle: "聚焦阅读当前邮件，隐藏中间列表窗格",
        keywords: "focus hide list pane 专注 隐藏 邮件列表",
    },
    PrefSearchItem {
        tab: PrefTab::FocusMode,
        row_id: "pref-focus-reader-view",
        title: "专注模式下开启简化阅读视图",
        subtitle: "进入专注模式时自动切换为纯文本精简视图",
        keywords: "focus reader view plain 专注 简化 阅读视图",
    },
    PrefSearchItem {
        tab: PrefTab::FocusMode,
        row_id: "pref-focus-fold-toolbar",
        title: "专注模式下折叠阅读器工具栏",
        subtitle: "把次要阅读操作收入「更多」菜单以减少视觉干扰",
        keywords: "focus fold toolbar overflow 专注 工具栏 折叠",
    },
    // ---- 侧边栏 ----
    PrefSearchItem {
        tab: PrefTab::Sidebar,
        row_id: "pref-default-view",
        title: "启动时打开的默认视图",
        subtitle: "选择打开「统一收件箱」或恢复上次关闭时的文件夹",
        keywords: "startup default view last folder unified 启动 视图 默认 上次",
    },
    PrefSearchItem {
        tab: PrefTab::Sidebar,
        row_id: "pref-show-accounts",
        title: "在侧边栏显示账号与文件夹列表",
        subtitle: "控制是否展开各邮箱账号及其文件夹树",
        keywords: "sidebar accounts folders list 侧边栏 账号 文件夹",
    },
    PrefSearchItem {
        tab: PrefTab::Sidebar,
        row_id: "pref-sidebar-contacts",
        title: "显示「联系人」入口",
        subtitle: "在侧边栏底部展示联系人管理入口",
        keywords: "sidebar contacts footer 侧边栏 联系人",
    },
    PrefSearchItem {
        tab: PrefTab::Sidebar,
        row_id: "pref-sidebar-attachments",
        title: "显示「附件总览」入口",
        subtitle: "在侧边栏底部展示附件画廊入口",
        keywords: "sidebar attachments gallery footer 侧边栏 附件",
    },
    PrefSearchItem {
        tab: PrefTab::Sidebar,
        row_id: "pref-remember-sidebar",
        title: "记住侧边栏折叠状态",
        subtitle: "重启后保持上次窄图标栏 / 完整侧栏的展开状态",
        keywords: "sidebar remember collapsed rail 侧边栏 记住 折叠",
    },
    PrefSearchItem {
        tab: PrefTab::Sidebar,
        row_id: "pref-rail-dots",
        title: "窄栏模式以未读红点代替数字",
        subtitle: "折叠为图标栏时用简洁小圆点指示未读邮件",
        keywords: "rail unread dots badge 窄栏 未读 红点 徽标",
    },
    PrefSearchItem {
        tab: PrefTab::Sidebar,
        row_id: "pref-unified-inbox",
        title: "显示统一视图导航项",
        subtitle: "分别控制统一收件箱、已加星标、已发送、草稿箱、已归档的可见性",
        keywords: "unified inbox starred sent drafts archive 统一 收件箱 星标 已发送 草稿 归档",
    },
    // ---- 邮件列表 ----
    PrefSearchItem {
        tab: PrefTab::MessageList,
        row_id: "pref-compact-list",
        title: "紧凑列表行样式",
        subtitle: "减小行高与内边距以同屏显示更多邮件",
        keywords: "compact list density rows 紧凑 列表 行高",
    },
    PrefSearchItem {
        tab: PrefTab::MessageList,
        row_id: "pref-show-avatars",
        title: "显示发件人头像",
        subtitle: "在邮件列表每行左侧显示字母头像圆章",
        keywords: "avatar sender photo initials list 头像 列表",
    },
    PrefSearchItem {
        tab: PrefTab::MessageList,
        row_id: "pref-list-group-date",
        title: "按日期分组邮件列表",
        subtitle: "在列表内按「今天 / 昨天 / 本周 / 更早」插入分组标题",
        keywords: "group date headers today yesterday 分组 日期 今天 昨天",
    },
    PrefSearchItem {
        tab: PrefTab::MessageList,
        row_id: "pref-list-search-always",
        title: "始终显示列表搜索栏",
        subtitle: "无需先点击放大镜按钮即始终展示搜索输入框",
        keywords: "search bar always open filter 搜索栏 常驻 始终显示",
    },
    PrefSearchItem {
        tab: PrefTab::MessageList,
        row_id: "pref-list-search-bottom",
        title: "搜索栏置于列表底部",
        subtitle: "将搜索输入与筛选芯片移动到列表窗格底部",
        keywords: "search bar bottom position 搜索栏 底部",
    },
    PrefSearchItem {
        tab: PrefTab::MessageList,
        row_id: "pref-list-bulk-bottom",
        title: "批量操作栏置于列表底部",
        subtitle: "多选邮件时将批量归档/删除/标记工具条置底",
        keywords: "bulk selection bar bottom 批量 操作栏 底部",
    },
    // ---- 会话 ----
    PrefSearchItem {
        tab: PrefTab::Conversations,
        row_id: "pref-thread-newest-first",
        title: "会话内最新邮件置顶",
        subtitle: "开启后最新回复显示在最上方，关闭则按时间从早到晚排列",
        keywords: "thread newest first order descending 会话 排序 最新 置顶",
    },
    PrefSearchItem {
        tab: PrefTab::Conversations,
        row_id: "pref-fold-messages-mode",
        title: "多封会话自动折叠策略",
        subtitle: "选择不折叠、仅折叠已读邮件或折叠除最新/当前封外的其余邮件",
        keywords: "fold collapse thread read all 会话 折叠 已读 展开",
    },
    PrefSearchItem {
        tab: PrefTab::Conversations,
        row_id: "pref-card-attachments",
        title: "在每张会话卡片中显示附件",
        subtitle: "在邮件正文中下方呈现附件卡片列表与保存按钮",
        keywords: "card attachments conversation 卡片 附件 会话",
    },
    // ---- 阅读 ----
    PrefSearchItem {
        tab: PrefTab::Reading,
        row_id: "pref-read-mark-mode",
        title: "自动标记为已读时机",
        subtitle: "选择选中即标已读、停留 2 秒后标已读或仅手动标记",
        keywords: "mark read delay manual shown 自动 已读 标记 延迟",
    },
    PrefSearchItem {
        tab: PrefTab::Reading,
        row_id: "pref-reader-position",
        title: "阅读器窗格位置",
        subtitle: "在右侧并排显示、在列表下方显示或关闭阅读窗格",
        keywords: "reader position right below off pane layout 阅读器 位置 右侧 下方 布局",
    },
    PrefSearchItem {
        tab: PrefTab::Reading,
        row_id: "pref-single-message-card",
        title: "单封邮件以卡片样式显示",
        subtitle: "关闭后单封邮件铺满阅读窗格边缘而不绘制卡片外框",
        keywords: "single message card border edge 阅读 单封 卡片",
    },
    PrefSearchItem {
        tab: PrefTab::Reading,
        row_id: "pref-message-theme",
        title: "邮件正文外观主题",
        subtitle: "跟随界面主题、始终浅色信纸或始终深色信纸",
        keywords: "message theme light dark paper 信纸 正文 主题 深色 浅色",
    },
    PrefSearchItem {
        tab: PrefTab::Reading,
        row_id: "pref-reader-zoom",
        title: "阅读器正文字号",
        subtitle: "调整邮件阅读正文的显示比例（50% ~ 250%）",
        keywords: "reader zoom font body 阅读器 正文 缩放 字号",
    },
    PrefSearchItem {
        tab: PrefTab::Reading,
        row_id: "pref-always-show-recipients",
        title: "始终显示收件人行",
        subtitle: "在发件人卡片头部固定展开「收件人：...」信息行",
        keywords: "recipients header to cc always show 收件人 卡片 头部",
    },
    PrefSearchItem {
        tab: PrefTab::Reading,
        row_id: "pref-reader-show-account-chip",
        title: "阅读器顶栏显示账号标签",
        subtitle: "在顶部动作栏显示当前邮件所属的邮箱账号芯片",
        keywords: "reader chip account topbar 阅读器 账号 标签",
    },
    PrefSearchItem {
        tab: PrefTab::Reading,
        row_id: "pref-reader-show-theme-switch",
        title: "阅读器顶栏显示信纸明暗切换",
        subtitle: "提供单封正文浅色/深色快捷开关按钮",
        keywords: "reader theme toggle switch 阅读器 明暗 切换",
    },
    PrefSearchItem {
        tab: PrefTab::Reading,
        row_id: "pref-reader-show-view-switch",
        title: "阅读器顶栏显示简化阅读视图按钮",
        subtitle: "显示纯文本/HTML 富文本视图切换按钮",
        keywords: "reader view plain html switch 阅读器 视图 纯文本",
    },
    PrefSearchItem {
        tab: PrefTab::Reading,
        row_id: "pref-reader-default-mode",
        title: "默认简化阅读视图行为",
        subtitle: "保持上次选择、打开邮件时默认开启或始终显示完整富文本",
        keywords: "reader default mode remember on off 简化视图 默认 纯文本",
    },
    // ---- 写信 ----
    PrefSearchItem {
        tab: PrefTab::Composing,
        row_id: "pref-compose-default-from",
        title: "默认发件账号",
        subtitle: "撰写全新邮件时默认选中的发件身份",
        keywords: "compose from default account sender 默认 发件人 写信",
    },
    PrefSearchItem {
        tab: PrefTab::Composing,
        row_id: "pref-compose-inline",
        title: "在主窗口中新建邮件",
        subtitle: "关闭时点击写信将在独立窗口中打开新邮件",
        keywords: "compose inline window pop out 新建 写信 独立窗口 主窗口",
    },
    PrefSearchItem {
        tab: PrefTab::Composing,
        row_id: "pref-reply-inline",
        title: "在主窗口中回复与转发",
        subtitle: "关闭时回复与转发将在独立窗口中打开；开启时在主窗口分屏对照原邮件",
        keywords: "reply forward inline split reader window pop out 内联 分屏 回复 转发 独立窗口",
    },
    PrefSearchItem {
        tab: PrefTab::Composing,
        row_id: "pref-signature-above-quote",
        title: "回复与转发时的签名位置",
        subtitle: "选择签名位于引用正文上方或下方（默认上方）",
        keywords: "signature above below quote reply forward 签名 引用 上方 下方 位置 回复",
    },
    PrefSearchItem {
        tab: PrefTab::Composing,
        row_id: "pref-signature-dashes",
        title: "在签名前添加 \"-- \" 标准分隔线",
        subtitle: "关闭后直接插入签名文本而不附加 RFC 分隔符",
        keywords: "signature dashes separator 签名 分隔符",
    },
    PrefSearchItem {
        tab: PrefTab::Composing,
        row_id: "pref-undo-send-secs",
        title: "撤销发送等待时长",
        subtitle: "点击发送后可反悔撤回的缓冲秒数（0 秒表示立即投递）",
        keywords: "undo send delay timer cancel 撤销 发送 延时 缓冲",
    },
    PrefSearchItem {
        tab: PrefTab::Composing,
        row_id: "pref-reply-header-template",
        title: "自定义回复引用头模板",
        subtitle: "支持 {name}、{address}、{date}、{time}、{subject} 占位符",
        keywords: "reply header attribution template 回复 引用 模板 占位符",
    },
    PrefSearchItem {
        tab: PrefTab::Composing,
        row_id: "pref-attachment-keywords",
        title: "遗漏附件检测关键词",
        subtitle: "主题或正文出现这些词但未添加附件时发出发送前确认",
        keywords: "attachment reminder keyword detect 附件 提醒 关键词 遗漏",
    },
    // ---- 隐私 ----
    PrefSearchItem {
        tab: PrefTab::Privacy,
        row_id: "pref-app-lock-status",
        title: "应用锁屏密码",
        subtitle: "设置用于解锁应用的本地密码，重启、空闲或后台超时后需密码解锁",
        keywords: "app lock passcode password 锁屏 密码 解锁 隐私 安全",
    },
    PrefSearchItem {
        tab: PrefTab::Privacy,
        row_id: "pref-app-lock-idle",
        title: "无操作自动锁定",
        subtitle: "连续未操作鼠标或键盘达到设定时间后自动锁定应用",
        keywords: "idle auto lock timeout 空闲 无操作 自动 锁定 超时",
    },
    PrefSearchItem {
        tab: PrefTab::Privacy,
        row_id: "pref-app-lock-background",
        title: "切到后台或最小化后自动锁定",
        subtitle: "切离窗口、最小化或隐藏到托盘达到设定时间后自动锁定",
        keywords: "background minimize tray auto lock 后台 最小化 托盘 锁定",
    },
    PrefSearchItem {
        tab: PrefTab::Privacy,
        row_id: "pref-app-lock-system",
        title: "系统锁屏或休眠时立即锁定",
        subtitle: "Windows 锁屏（Win+L）、切换用户或休眠时立即锁定应用",
        keywords: "windows lock screen suspend sleep win+l 系统 锁屏 休眠 睡眠",
    },
    PrefSearchItem {
        tab: PrefTab::Privacy,
        row_id: "pref-block-remote-images",
        title: "默认屏蔽邮件中的远程图像",
        subtitle: "阻止未加入白名单发件人的外部追踪像素与图片自动加载",
        keywords: "privacy remote images block tracking pixel 隐私 远程 图像 屏蔽 追踪",
    },
    PrefSearchItem {
        tab: PrefTab::Privacy,
        row_id: "pref-show-remote-banner",
        title: "显示远程图像已拦截横幅",
        subtitle: "关闭后静默屏蔽远程图片，不在阅读卡片顶部显示提示条",
        keywords: "remote banner notification blocked 拦截 横幅 提示",
    },
    PrefSearchItem {
        tab: PrefTab::Privacy,
        row_id: "pref-clean-links",
        title: "自动净化邮件链接追踪参数",
        subtitle: "渲染 HTML 正文时剥离 utm_*、fbclid、gclid、spm 等跟踪查询参数",
        keywords: "clean links utm fbclid gclid spm tracking 链接 净化 追踪 参数",
    },
    // ---- 日期和时间 ----
    PrefSearchItem {
        tab: PrefTab::DateTime,
        row_id: "pref-date-style",
        title: "日期显示格式",
        subtitle: "调整列表与阅读器头部中的月/日/年顺序",
        keywords: "date format month day year ymd mdy 日期 格式",
    },
    PrefSearchItem {
        tab: PrefTab::DateTime,
        row_id: "pref-clock-style",
        title: "时间制式（12 / 24 小时）",
        subtitle: "调整时间显示为 24 小时制或 12 小时 AM/PM 制",
        keywords: "clock time 12h 24h am pm 时间 小时制 格式",
    },
    PrefSearchItem {
        tab: PrefTab::DateTime,
        row_id: "pref-datetime-preview",
        title: "日期时间格式实时预览",
        subtitle: "查看当前日期与时间制式在列表及阅读器中的显示效果",
        keywords: "date time preview format 日期 时间 预览",
    },
    // ---- 系统 ----
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-close-to-minimize",
        title: "关闭主窗口时最小化到托盘",
        subtitle: "点击关闭按钮时保持后台运行并常驻系统托盘",
        keywords: "close tray minimize 托盘 关闭 最小化 后台",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-minimize-to-tray",
        title: "最小化时隐藏到托盘",
        subtitle: "最小化窗口后仅保留系统托盘图标",
        keywords: "minimize tray hide 托盘 最小化 隐藏",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-start-fullscreen",
        title: "启动时全屏",
        subtitle: "启动 KiteMail 主窗口后自动进入全屏模式",
        keywords: "fullscreen startup window 启动 全屏",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-single-key-shortcuts",
        title: "启用单键快捷键",
        subtitle: "开启 Gmail 风格单键导航（j / k / r / a / d / s / m）",
        keywords: "shortcut keybindings gmail single key 快捷键 单键",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-status-bar-top",
        title: "将状态栏置于窗口顶部",
        subtitle: "仅将连接与同步状态栏移动至主内容顶部（操作提示仍在底部）",
        keywords: "status bar top bottom 状态栏 顶部 底部",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-data-dir",
        title: "程序配置目录",
        subtitle: "查看 preferences.toml、accounts.toml、storage.toml 与 global.db 路径",
        keywords: "system config data directory path portable sqlite global 系统 配置 目录 路径 便携",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-mail-data-dir",
        title: "邮件存储目录",
        subtitle: "查看或更换各账号 mail.db / content.db 与附件的独立存储目录",
        keywords: "mail data directory storage path migrate reuse portable 邮件 存储 独立 目录 路径 迁移 复用 便携",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-clear-body-cache",
        title: "清除本地邮件正文缓存",
        subtitle: "移除已缓存的 HTML / 纯文本正文、本地附件缓存及全文索引（FTS5），保留账号配置与邮件列表",
        keywords: "clear body cache storage clean fts5 attachment 清除 正文 附件 索引 缓存 磁盘",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-check-updates",
        title: "启动时检查更新",
        subtitle: "启动后读取 GitHub 最新发布并在「关于 KiteMail」提示可用更新",
        keywords: "update upgrade release github 更新 升级 新版本",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-about-check-updates",
        title: "手动检查更新与安装",
        subtitle: "在「关于 KiteMail」立即检查 GitHub 最新发布并一键下载安装",
        keywords: "check update install download release 检查 更新 安装 下载",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-about-version",
        title: "KiteMail 版本与引擎信息",
        subtitle: "查看当前客户端版本与桌面底层框架说明",
        keywords: "about version gpui info 关于 版本",
    },
    // ---- 备份 ----
    PrefSearchItem {
        tab: PrefTab::Backup,
        row_id: "pref-backup-export",
        title: "导出配置备份文件",
        subtitle: "将所有偏好设置与账号服务器参数导出为 TOML 文件（不含密码与邮件）",
        keywords: "backup export toml config settings 备份 导出 配置",
    },
    PrefSearchItem {
        tab: PrefTab::Backup,
        row_id: "pref-backup-import",
        title: "从备份文件恢复配置",
        subtitle: "校验 TOML 备份文件版本与结构并在确认后恢复设置与账号配置",
        keywords: "backup import restore toml config 备份 导入 恢复",
    },
    PrefSearchItem {
        tab: PrefTab::Backup,
        row_id: "pref-archive-mbox",
        title: "导入 .mbox 到本机归档",
        subtitle: "选择本地 .mbox / .mbx 文件并导入至指定本机 Maildir 归档文件夹",
        keywords: "archive mbox mbx maildir import local 本机 归档 导入 邮件",
    },
    PrefSearchItem {
        tab: PrefTab::Backup,
        row_id: "pref-archive-export",
        title: "导出文件夹为 .mbox 或 Maildir",
        subtitle: "将已缓存账号文件夹或本机归档文件夹导出为 .mbox 单文件或 Maildir 目录",
        keywords: "archive export mbox maildir folder local 导出 归档 文件夹 邮件",
    },
    PrefSearchItem {
        tab: PrefTab::Backup,
        row_id: "pref-archive-overview",
        title: "本机归档概览",
        subtitle: "查看本机 Maildir 归档文件夹邮件数、未读数并一键导出为 .mbox",
        keywords: "archive local maildir folders list stats 本机 归档 概览 统计",
    },
    // ---- WP-05 新增设置项索引 ----
    PrefSearchItem {
        tab: PrefTab::Senders,
        row_id: "pref-blocked-senders",
        title: "已屏蔽发件人黑名单",
        subtitle: "添加或移除要屏蔽的发件人邮箱地址或域名",
        keywords: "blocked senders blacklist spam block 发件人 黑名单 屏蔽 拦截",
    },
    PrefSearchItem {
        tab: PrefTab::General,
        row_id: "pref-metered-save-data",
        title: "按流量计费连接省流",
        subtitle: "计费网络下暂停后台历史索引与未主动请求的远程图片，保留手动同步、打开正文、下载与发信",
        keywords: "metered connection save data network 按流量计费 省流 网络",
    },
    PrefSearchItem {
        tab: PrefTab::General,
        row_id: "pref-notification-sound",
        title: "新邮件提示音",
        subtitle: "收到新邮件弹出通知时播放提示音效",
        keywords: "sound audio notification chime ringtone 提示音 音效 声音",
    },
    PrefSearchItem {
        tab: PrefTab::General,
        row_id: "pref-notification-sound-choice",
        title: "提示音选择与试听",
        subtitle: "选择内置提示音（Click / Hum / String / Swing）并随时试听",
        keywords: "sound choice preview click hum string swing 提示音 选择 试听",
    },
    PrefSearchItem {
        tab: PrefTab::General,
        row_id: "pref-send-sound",
        title: "发送邮件提示音",
        subtitle: "邮件经服务器确认发出后播放提示音",
        keywords: "send sound audio chime 发送 提示音",
    },
    PrefSearchItem {
        tab: PrefTab::General,
        row_id: "pref-notify-btn-mark-read",
        title: "通知操作按钮",
        subtitle: "选择桌面通知上显示的快捷操作（最多 3 项）",
        keywords: "notification buttons actions mark read archive delete reply 通知 按钮",
    },
    PrefSearchItem {
        tab: PrefTab::Appearance,
        row_id: "pref-toolbar-reply",
        title: "阅读器工具栏按钮编辑器",
        subtitle: "自定义阅读器工具栏左组、右组与隐藏按钮及排序",
        keywords: "toolbar editor buttons reader left right 工具栏 按钮 排序 隐藏",
    },
    PrefSearchItem {
        tab: PrefTab::FocusMode,
        row_id: "pref-focus-rail-sidebar",
        title: "专注模式：侧边栏、统一视图、分区与列表细节",
        subtitle: "完整 34 项专注模式开关（折叠图标栏、隐藏账号、统一视图、摘要行数等）",
        keywords: "focus mode rail unified sections list avatars stars attachments 专注模式 图标栏 摘要",
    },
    PrefSearchItem {
        tab: PrefTab::Sidebar,
        row_id: "pref-unified-junk",
        title: "统一视图：垃圾邮件 / 废纸篓 / 稍后处理",
        subtitle: "控制侧边栏统一视图中垃圾邮件、废纸篓与稍后处理入口显隐",
        keywords: "unified junk trash snoozed sidebar 垃圾邮件 废纸篓 稍后处理",
    },
    PrefSearchItem {
        tab: PrefTab::Sidebar,
        row_id: "pref-sidebar-filtered",
        title: "侧边栏分区：筛选文件夹",
        subtitle: "控制未读、星标等筛选文件夹分区在侧边栏的显示",
        keywords: "sidebar sections filtered 筛选 分区",
    },
    PrefSearchItem {
        tab: PrefTab::Sidebar,
        row_id: "pref-sidebar-smart",
        title: "侧边栏分区：智能文件夹",
        subtitle: "控制智能文件夹分区在侧边栏的显示",
        keywords: "sidebar sections smart folders 智能文件夹 分区",
    },
    PrefSearchItem {
        tab: PrefTab::Sidebar,
        row_id: "pref-sidebar-tags",
        title: "侧边栏分区：标签",
        subtitle: "控制自定义标签分区在侧边栏的显示",
        keywords: "sidebar sections tags 标签 分区",
    },
    PrefSearchItem {
        tab: PrefTab::MessageList,
        row_id: "pref-list-layout",
        title: "消息列表布局",
        subtitle: "切换经典双行卡片或宽表列视图",
        keywords: "message list layout cards wide 列表 布局 宽表",
    },
    PrefSearchItem {
        tab: PrefTab::MessageList,
        row_id: "pref-list-preview-lines",
        title: "列表正文摘要行数",
        subtitle: "设置邮件列表中每行显示 1 ~ 3 行正文摘要",
        keywords: "preview lines excerpt snippet summary 列表 摘要 行数",
    },
    PrefSearchItem {
        tab: PrefTab::MessageList,
        row_id: "pref-list-show-headings",
        title: "列表列顺序与显隐编辑器",
        subtitle: "自定义宽表模式 12 列（星标/发件人/主题/标签/附件/日期等）的顺序与显隐",
        keywords: "columns headings order hide show list 列 顺序 显隐 表头",
    },
    PrefSearchItem {
        tab: PrefTab::Privacy,
        row_id: "pref-spoof-banner",
        title: "警告仿冒域名发件人",
        subtitle: "检测到疑似钓鱼仿冒域名时在阅读器顶部显示警告横幅",
        keywords: "spoof lookalike phishing warning domain 仿冒 钓鱼 域名 警告",
    },
    PrefSearchItem {
        tab: PrefTab::Privacy,
        row_id: "pref-use-gravatar",
        title: "加载发件人 Gravatar 头像",
        subtitle: "通过发件人邮箱哈希请求 Gravatar 公开头像",
        keywords: "gravatar avatar sender 头像",
    },
    PrefSearchItem {
        tab: PrefTab::Privacy,
        row_id: "pref-sender-logos",
        title: "显示发件人公司徽标",
        subtitle: "按发件人域名抓取企业品牌 Favicon 徽标",
        keywords: "sender company logo favicon brand domain 公司 徽标 品牌",
    },
    PrefSearchItem {
        tab: PrefTab::Privacy,
        row_id: "pref-read-receipt",
        title: "发送已读回执",
        subtitle: "设置收到已读回执请求时的策略（每次询问 / 总是发送 / 从不发送）",
        keywords: "read receipt mdn ask always never 已读回执 询问",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-start-at-login",
        title: "登录 Windows 时自动启动",
        subtitle: "将 KiteMail 添加到当前用户开机自启注册表项",
        keywords: "start at login autostart startup boot registry 开机 自启 登录",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-proxy-mode",
        title: "网络代理模式",
        subtitle: "切换跟随系统、手动配置（HTTP / SOCKS5）或直连模式",
        keywords: "proxy network http socks5 manual system direct 代理 网络 手动 直连",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-network-proxy",
        title: "手动代理服务器与当前状态",
        subtitle: "查看当前代理生效状态并配置 HTTP / SOCKS5 主机、端口、认证与绕过列表",
        keywords: "proxy host port socks5 http auth bypass 代理 服务器 端口 绕过",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-link-open-mode",
        title: "邮件内链接打开方式",
        subtitle: "选择系统默认浏览器或指定 Edge / Chrome / Firefox 打开链接",
        keywords: "open links browser edge chrome firefox 链接 浏览器",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-storage-stats",
        title: "本地缓存与附件占用",
        subtitle: "实时查看本地数据目录磁盘占用大小与文件数量",
        keywords: "storage disk size cache attachments 磁盘 占用 缓存 大小",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-keep-downloads",
        title: "已下载邮件保留时长",
        subtitle: "设置本地缓存邮件正文的保留天数（永久 / 1年 / 90天 / 30天）",
        keywords: "keep downloaded mail retention days 保留 天数 缓存",
    },
    PrefSearchItem {
        tab: PrefTab::System,
        row_id: "pref-export-log",
        title: "导出诊断日志与打开日志目录",
        subtitle: "导出脱敏后的环境、缓存统计、偏好摘要与 kitemail.log 最近运行日志，或直接打开 logs 目录",
        keywords: "export diagnostics log debug folder dir 导出 诊断 日志 目录",
    },
    // ---- WP-06 新增 8 个一级分类 ----
    PrefSearchItem {
        tab: PrefTab::OpenPgp,
        row_id: "pref-openpgp-engine",
        title: "本机 GnuPG 引擎",
        subtitle: "检测 gpg.exe（PATH 与常见安装路径），读取版本与真实密钥环",
        keywords: "openpgp pgp gpg engine detect keyring 引擎 检测 密钥环",
    },
    PrefSearchItem {
        tab: PrefTab::OpenPgp,
        row_id: "pref-openpgp-policy",
        title: "OpenPGP 发件加密策略",
        subtitle: "配置从不 / 自动 / 必须加密策略（Graph 账号采用内联 OpenPGP 发送，兼容 Exchange，加密时附件自动转为 .pgp）",
        keywords: "openpgp pgp gpg outbound encrypt policy never auto require 发件 加密 策略",
    },
    PrefSearchItem {
        tab: PrefTab::OpenPgp,
        row_id: "pref-openpgp-inbound",
        title: "收到加密邮件时自动解密 / 验签",
        subtitle: "命中 PGP/MIME 或内联 PGP 且本机引擎可用时调用 gpg 处理并在阅读器顶部提示",
        keywords: "openpgp pgp gpg inbound decrypt verify 自动 解密 验签",
    },
    PrefSearchItem {
        tab: PrefTab::OpenPgp,
        row_id: "pref-openpgp-wkd",
        title: "WKD 公钥自动发现",
        subtitle: "通过 Web Key Directory 自动查询收件人 OpenPGP 公钥",
        keywords: "openpgp pgp gpg key wkd discovery 公钥 自动发现",
    },
    PrefSearchItem {
        tab: PrefTab::OpenPgp,
        row_id: "pref-openpgp-keyserver",
        title: "OpenPGP 密钥服务器（Keyserver）",
        subtitle: "配置 keys.openpgp.org 等 HKP/HTTPS 密钥服务器地址与上传/查询公钥",
        keywords: "openpgp pgp gpg keyserver hkp keys.openpgp.org 密钥服务器",
    },
    PrefSearchItem {
        tab: PrefTab::CloudStorage,
        row_id: "pref-cloud-threshold",
        title: "云存储与超大附件自动上传",
        subtitle: "配置 Nextcloud / WebDAV / Amazon S3 / Dropbox 云盘账号及自动上传阈值",
        keywords: "cloud storage nextcloud webdav s3 dropbox attachment amazon 云存储 云盘 超大附件 对象存储",
    },
    PrefSearchItem {
        tab: PrefTab::ContactsSources,
        row_id: "pref-contacts-auto-collect",
        title: "通讯录源与 CardDAV 同步",
        subtitle: "管理 CardDAV 远程通讯录源及自动收集发件人开关",
        keywords: "contacts carddav icloud nextcloud fastmail sync 通讯录 联系人 同步",
    },
    PrefSearchItem {
        tab: PrefTab::Tags,
        row_id: "pref-tags-manage",
        title: "自定义邮件标签与快捷键",
        subtitle: "增删改自定义标签、调色板颜色圆点与快捷键 1..9 绑定",
        keywords: "tags label color shortcut 1..9 sqlite 标签 颜色 快捷键",
    },
    PrefSearchItem {
        tab: PrefTab::Filters,
        row_id: "pref-filters-manage",
        title: "邮件自动化过滤器规则",
        subtitle: "创建匹配条件与自动归档/移动/标星/打标签规则，并立即在现有邮件上运行",
        keywords: "filters rules automation archive star move 过滤器 规则 自动",
    },
    PrefSearchItem {
        tab: PrefTab::Filters,
        row_id: "pref-filters-forward-confirm",
        title: "允许按规则自动转发",
        subtitle: "确认后新到达的匹配邮件会通过发件箱投递到转发目标；同一封邮件同一目标只转发一次",
        keywords: "filters forward auto delivery confirm 过滤器 自动转发 确认",
    },
    PrefSearchItem {
        tab: PrefTab::SmartFolders,
        row_id: "pref-smart-folders",
        title: "智能文件夹",
        subtitle: "基于搜索表达式创建动态虚拟文件夹（名称 + 图标 + 查询语句）",
        keywords: "smart folders saved search query virtual 智能文件夹 搜索 虚拟",
    },
    PrefSearchItem {
        tab: PrefTab::Translation,
        row_id: "pref-translation-engine",
        title: "邮件翻译引擎与接口管理",
        subtitle: "配置多个可命名自定义接口、OpenAI 兼容（DeepSeek 等）/ DeepL / Google / Microsoft / LibreTranslate、模型与提示词",
        keywords: "translation translate openai deepseek deepl libretranslate google microsoft llm model prompt custom endpoint 多接口 自定义接口 命名 翻译 模型 提示词",
    },
    PrefSearchItem {
        tab: PrefTab::Translation,
        row_id: "pref-translation-openai-preset",
        title: "OpenAI 兼容服务商预设",
        subtitle: "一键填充 DeepSeek、OpenAI 等兼容接口 Base URL 与推荐模型",
        keywords: "translation openai deepseek preset endpoint 翻译 预设 服务商",
    },
    PrefSearchItem {
        tab: PrefTab::Translation,
        row_id: "pref-translation-target",
        title: "默认翻译目标语言",
        subtitle: "设置阅读器与写信页一键翻译的默认目标语言",
        keywords: "translation target language chinese english 翻译 目标 语言",
    },
    PrefSearchItem {
        tab: PrefTab::Translation,
        row_id: "pref-translation-reader",
        title: "在阅读器中启用翻译入口",
        subtitle: "控制阅读器工具栏与会话卡片中的翻译按钮显隐",
        keywords: "translation reader button toggle 翻译 阅读器 开关",
    },
    PrefSearchItem {
        tab: PrefTab::Translation,
        row_id: "pref-translation-composer",
        title: "在写信页中启用翻译入口",
        subtitle: "控制写信工具栏中的译文辅助按钮显隐",
        keywords: "translation composer button toggle 翻译 写信 开关",
    },
    PrefSearchItem {
        tab: PrefTab::Mcp,
        row_id: "pref-mcp-enabled",
        title: "启用本地 MCP Server",
        subtitle: "开启或关闭本地命名管道 MCP 服务，供外部 AI 助手接入",
        keywords: "mcp model context protocol ai assistant pipe socket 助手 管道 启用",
    },
    PrefSearchItem {
        tab: PrefTab::Mcp,
        row_id: "pref-mcp-read",
        title: "MCP 权限：读取邮件列表与正文",
        subtitle: "允许 AI 客户端通过 MCP 读取账号目录与邮件正文",
        keywords: "mcp permission read mail list body 权限 读取 邮件",
    },
    PrefSearchItem {
        tab: PrefTab::Mcp,
        row_id: "pref-mcp-search",
        title: "MCP 权限：全文搜索邮件",
        subtitle: "允许 AI 客户端调用本地 FTS5 搜索邮件",
        keywords: "mcp permission search fts 权限 搜索",
    },
    PrefSearchItem {
        tab: PrefTab::Mcp,
        row_id: "pref-mcp-draft",
        title: "MCP 权限：创建本地草稿",
        subtitle: "允许 AI 客户端保存本地草稿（绝不自动发送邮件）",
        keywords: "mcp permission draft compose 权限 草稿",
    },
    PrefSearchItem {
        tab: PrefTab::Mcp,
        row_id: "pref-mcp-flags",
        title: "MCP 权限：修改星标与已读状态",
        subtitle: "允许 AI 客户端标记已读/未读或切换星标",
        keywords: "mcp permission flags star read unread 权限 星标 已读",
    },
];

/// 按查询词检索设置项并排序：标题前向/子串命中优先，最多返回 60 条。
pub(crate) fn filter_search_items(query: &str) -> Vec<&'static PrefSearchItem> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }

    let mut scored: Vec<(u8, usize, &'static PrefSearchItem)> = SEARCH_ITEMS
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            if !PrefTab::ALL.contains(&item.tab) {
                return None;
            }
            let title = item.title.to_lowercase();
            let subtitle = item.subtitle.to_lowercase();
            let tab_label = item.tab.label().to_lowercase();
            let keywords = item.keywords.to_lowercase();

            let score = if title.starts_with(&q) {
                4
            } else if title.contains(&q) {
                3
            } else if subtitle.contains(&q) || tab_label.contains(&q) {
                2
            } else if keywords.contains(&q) {
                1
            } else {
                return None;
            };
            Some((score, idx, item))
        })
        .collect();

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.truncate(60);
    scored.into_iter().map(|(_, _, item)| item).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_search_items_ranks_title_matches_and_caps_at_60() {
        assert!(filter_search_items("   ").is_empty());

        let remote = filter_search_items("远程图像");
        assert!(!remote.is_empty());
        assert!(!remote.iter().any(|item| item.tab == PrefTab::Senders));
        assert!(remote.iter().any(|item| item.tab == PrefTab::Privacy));

        let privacy_prefix = filter_search_items("默认屏蔽");
        assert!(!privacy_prefix.is_empty());
        assert_eq!(privacy_prefix[0].tab, PrefTab::Privacy);

        // 单字符宽泛命中应被上限裁剪为 <= 60。
        let broad = filter_search_items("a");
        assert!(!broad.is_empty());
        assert!(broad.len() <= 60);

        let compose_hits = filter_search_items("在主窗口中新建邮件");
        assert!(compose_hits
            .iter()
            .any(|item| item.row_id == "pref-compose-inline"));

        let reply_hits = filter_search_items("在主窗口中回复与转发");
        assert!(reply_hits
            .iter()
            .any(|item| item.row_id == "pref-reply-inline"));

        let lock_hits = filter_search_items("锁屏");
        assert!(lock_hits
            .iter()
            .any(|item| item.tab == PrefTab::Privacy && item.row_id == "pref-app-lock-status"));
        let pwd_hits = filter_search_items("密码");
        assert!(pwd_hits.iter().any(|item| item.tab == PrefTab::Privacy));

        // 已隐藏的 MCP 标签页不应出现在搜索结果中。
        let mcp_hits = filter_search_items("mcp");
        assert!(!mcp_hits.iter().any(|item| item.tab == PrefTab::Mcp));

        let proxy_hits = filter_search_items("代理");
        assert!(proxy_hits
            .iter()
            .any(|item| item.tab == PrefTab::System && item.row_id == "pref-proxy-mode"));
        assert!(proxy_hits
            .iter()
            .any(|item| item.tab == PrefTab::System && item.row_id == "pref-network-proxy"));

        let socks_hits = filter_search_items("socks5");
        assert!(socks_hits
            .iter()
            .any(|item| item.tab == PrefTab::System && item.row_id == "pref-proxy-mode"));
        assert!(socks_hits
            .iter()
            .any(|item| item.tab == PrefTab::System && item.row_id == "pref-network-proxy"));
    }

    #[test]
    fn search_items_cover_every_pref_tab() {
        for tab in PrefTab::ALL {
            assert!(
                SEARCH_ITEMS.iter().any(|item| item.tab == *tab),
                "missing search entry for tab {:?}",
                tab
            );
        }
    }

    #[test]
    fn search_items_include_openpgp_forward_confirm_and_unavailable_boundaries() {
        for expected_id in [
            "pref-openpgp-engine",
            "pref-openpgp-policy",
            "pref-openpgp-inbound",
            "pref-filters-forward-confirm",
            "pref-archive-mbox",
            "pref-archive-export",
            "pref-archive-overview",
        ] {
            assert!(
                SEARCH_ITEMS.iter().any(|item| item.row_id == expected_id),
                "missing search entry {expected_id}"
            );
        }
        let cloud = SEARCH_ITEMS
            .iter()
            .find(|item| item.row_id == "pref-cloud-threshold")
            .unwrap();
        assert!(cloud.subtitle.contains("Nextcloud"));
        assert!(cloud.subtitle.contains("WebDAV"));
        assert!(cloud.subtitle.contains("S3"));
        assert!(cloud.subtitle.contains("Dropbox"));
        assert!(!cloud.subtitle.contains("暂未开放"));
        let trans = SEARCH_ITEMS
            .iter()
            .find(|item| item.row_id == "pref-translation-engine")
            .unwrap();
        assert!(trans.subtitle.contains("OpenAI 兼容"));
        assert!(trans.subtitle.contains("DeepL"));
        assert!(trans.subtitle.contains("Microsoft"));
        assert!(trans.subtitle.contains("LibreTranslate"));

        let app_icon = SEARCH_ITEMS
            .iter()
            .find(|item| item.row_id == "pref-app-icon")
            .unwrap();
        assert!(!app_icon.subtitle.contains("仅内置一套"));
        assert!(!app_icon.subtitle.contains("就绪后开放"));
        assert!(filter_search_items("jmap")
            .iter()
            .any(|item| item.tab == PrefTab::MailAccounts));
        assert!(filter_search_items("pop3")
            .iter()
            .any(|item| item.tab == PrefTab::MailAccounts));
    }

    #[test]
    fn search_items_row_ids_follow_consistent_format_and_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for item in SEARCH_ITEMS {
            assert!(
                item.row_id.starts_with("pref-"),
                "row_id must start with `pref-`: {:?}",
                item
            );
            assert!(
                item.row_id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "row_id contains invalid characters: {}",
                item.row_id
            );
            assert!(
                seen.insert(item.row_id),
                "duplicate row_id in SEARCH_ITEMS: {}",
                item.row_id
            );
        }
    }
}
