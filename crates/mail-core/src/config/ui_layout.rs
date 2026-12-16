// ---------------------------------------------------------------------------
// 可枚举配置（工具栏按钮 / 列表列 / 通知按钮）与辅助统计。
// ---------------------------------------------------------------------------

/// 内置新邮件提示音名（无音频后端时仅存配置）。
pub const BUILTIN_SOUNDS: [&str; 4] = ["click", "hum", "string", "swing"];

/// 阅读器工具栏上的一个按钮。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolbarItem {
    Reply,
    ReplyAll,
    Forward,
    Star,
    Archive,
    Snooze,
    Delete,
    Spam,
    ReadUnread,
    Tags,
    MoveTo,
    Find,
    Print,
}

impl ToolbarItem {
    pub const ALL: [ToolbarItem; 13] = [
        ToolbarItem::Reply,
        ToolbarItem::ReplyAll,
        ToolbarItem::Forward,
        ToolbarItem::Star,
        ToolbarItem::Archive,
        ToolbarItem::Snooze,
        ToolbarItem::Delete,
        ToolbarItem::Spam,
        ToolbarItem::ReadUnread,
        ToolbarItem::Tags,
        ToolbarItem::MoveTo,
        ToolbarItem::Find,
        ToolbarItem::Print,
    ];

    /// 写入配置的稳定名。
    pub fn key(self) -> &'static str {
        match self {
            ToolbarItem::Reply => "reply",
            ToolbarItem::ReplyAll => "reply_all",
            ToolbarItem::Forward => "forward",
            ToolbarItem::Star => "star",
            ToolbarItem::Archive => "archive",
            ToolbarItem::Snooze => "snooze",
            ToolbarItem::Delete => "delete",
            ToolbarItem::Spam => "spam",
            ToolbarItem::ReadUnread => "read_unread",
            ToolbarItem::Tags => "tags",
            ToolbarItem::MoveTo => "move_to",
            ToolbarItem::Find => "find",
            ToolbarItem::Print => "print",
        }
    }

    pub fn from_key(key: &str) -> Option<ToolbarItem> {
        ToolbarItem::ALL.iter().copied().find(|i| i.key() == key)
    }

    /// 设置页芯片的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            ToolbarItem::Reply => "回复",
            ToolbarItem::ReplyAll => "全部回复",
            ToolbarItem::Forward => "转发",
            ToolbarItem::Star => "星标",
            ToolbarItem::Archive => "归档",
            ToolbarItem::Snooze => "稍后处理",
            ToolbarItem::Delete => "删除",
            ToolbarItem::Spam => "垃圾邮件",
            ToolbarItem::ReadUnread => "已读 / 未读",
            ToolbarItem::Tags => "标签",
            ToolbarItem::MoveTo => "移动到",
            ToolbarItem::Find => "查找",
            ToolbarItem::Print => "打印",
        }
    }
}

/// 阅读器工具栏布局：左组（始终显示，最多 [`ReaderToolbarLayout::LEFT_MAX`] 个）、
/// 右组（窄窗折叠进 ⋯）与未显示池（两个列表都不含即隐藏）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReaderToolbarLayout {
    pub left: Vec<ToolbarItem>,
    pub right: Vec<ToolbarItem>,
}

impl Default for ReaderToolbarLayout {
    fn default() -> Self {
        ReaderToolbarLayout {
            left: vec![
                ToolbarItem::Reply,
                ToolbarItem::ReplyAll,
                ToolbarItem::Forward,
                ToolbarItem::Star,
                ToolbarItem::Archive,
                ToolbarItem::Spam,
                ToolbarItem::Delete,
            ],
            right: vec![
                ToolbarItem::Snooze,
                ToolbarItem::Tags,
                ToolbarItem::ReadUnread,
                ToolbarItem::MoveTo,
                ToolbarItem::Find,
                ToolbarItem::Print,
            ],
        }
    }
}

impl ReaderToolbarLayout {
    /// 左组最多容纳的按钮数。
    pub const LEFT_MAX: usize = 7;

    /// 从配置 key 列表重建（去重、跳过未知名、左组截断到上限）。
    pub fn from_keys(left: &[String], right: &[String]) -> Self {
        let parse = |keys: &[String]| -> Vec<ToolbarItem> {
            keys.iter()
                .filter_map(|k| ToolbarItem::from_key(k))
                .collect()
        };
        let mut layout = ReaderToolbarLayout {
            left: parse(left),
            right: parse(right),
        };
        layout.sanitize();
        layout
    }

    /// 按钮在哪一组（不在两组即隐藏）。
    pub fn side(&self, item: ToolbarItem) -> Option<ToolbarSide> {
        if self.left.contains(&item) {
            Some(ToolbarSide::Left)
        } else if self.right.contains(&item) {
            Some(ToolbarSide::Right)
        } else {
            None
        }
    }

    /// 未显示的按钮（规范顺序）。
    pub fn hidden(&self) -> Vec<ToolbarItem> {
        ToolbarItem::ALL
            .iter()
            .copied()
            .filter(|i| self.side(*i).is_none())
            .collect()
    }

    /// 把 `item` 放到 `side` 的 `index` 处（钳制）；`None` 隐藏。左组满员时不动。
    pub fn place(&mut self, item: ToolbarItem, side: Option<ToolbarSide>, index: usize) {
        if side == Some(ToolbarSide::Left)
            && !self.left.contains(&item)
            && self.left.len() >= Self::LEFT_MAX
        {
            return;
        }
        self.left.retain(|i| *i != item);
        self.right.retain(|i| *i != item);
        let list = match side {
            Some(ToolbarSide::Left) => &mut self.left,
            Some(ToolbarSide::Right) => &mut self.right,
            None => return,
        };
        let index = index.min(list.len());
        list.insert(index, item);
    }

    /// 在所属组内把 `item` 上移（`-1`）或下移（`1`）；越界即不动。
    pub fn move_within(&mut self, item: ToolbarItem, delta: isize) {
        let list = match self.side(item) {
            Some(ToolbarSide::Left) => &mut self.left,
            Some(ToolbarSide::Right) => &mut self.right,
            None => return,
        };
        if let Some(pos) = list.iter().position(|i| *i == item) {
            let next = pos as isize + delta;
            if next >= 0 && (next as usize) < list.len() {
                list.remove(pos);
                list.insert(next as usize, item);
            }
        }
    }

    /// 去重并把左组截断到上限。
    fn sanitize(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.left.retain(|i| seen.insert(*i));
        self.right.retain(|i| seen.insert(*i));
        self.left.truncate(Self::LEFT_MAX);
    }
}

/// 工具栏按钮所在侧。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolbarSide {
    Left,
    Right,
}

/// 单行宽表消息列表的一列（共 12 列）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ListColumn {
    Star,
    Replied,
    Sender,
    Recipients,
    Correspondents,
    Subject,
    Tags,
    Attachment,
    Importance,
    Account,
    Due,
    Date,
}

impl ListColumn {
    pub const ALL: [ListColumn; 12] = [
        ListColumn::Star,
        ListColumn::Replied,
        ListColumn::Sender,
        ListColumn::Recipients,
        ListColumn::Correspondents,
        ListColumn::Subject,
        ListColumn::Tags,
        ListColumn::Attachment,
        ListColumn::Importance,
        ListColumn::Account,
        ListColumn::Due,
        ListColumn::Date,
    ];

    /// 单行列表默认显示的列。
    pub const DEFAULT: [ListColumn; 7] = [
        ListColumn::Star,
        ListColumn::Replied,
        ListColumn::Sender,
        ListColumn::Subject,
        ListColumn::Tags,
        ListColumn::Attachment,
        ListColumn::Date,
    ];

    pub fn key(self) -> &'static str {
        match self {
            ListColumn::Star => "star",
            ListColumn::Replied => "replied",
            ListColumn::Sender => "sender",
            ListColumn::Recipients => "recipients",
            ListColumn::Correspondents => "correspondents",
            ListColumn::Subject => "subject",
            ListColumn::Tags => "tags",
            ListColumn::Attachment => "attachment",
            ListColumn::Importance => "importance",
            ListColumn::Account => "account",
            ListColumn::Due => "due",
            ListColumn::Date => "date",
        }
    }

    pub fn from_key(key: &str) -> Option<ListColumn> {
        ListColumn::ALL.iter().copied().find(|c| c.key() == key)
    }

    /// 设置页芯片的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            ListColumn::Star => "星标",
            ListColumn::Replied => "已回复",
            ListColumn::Sender => "发件人",
            ListColumn::Recipients => "收件人",
            ListColumn::Correspondents => "往来联系人",
            ListColumn::Subject => "主题",
            ListColumn::Tags => "标签",
            ListColumn::Attachment => "附件",
            ListColumn::Importance => "重要性",
            ListColumn::Account => "账号",
            ListColumn::Due => "截止日期",
            ListColumn::Date => "日期",
        }
    }

    /// 从保存的 key 列表还原显示列：跳过未知名并去重；主题列是占满剩余
    /// 宽度的弹性列，因此始终保留（缺省插到发件人之后）。
    pub fn from_keys(keys: &[String]) -> Vec<ListColumn> {
        let mut out: Vec<ListColumn> = Vec::new();
        for c in keys.iter().filter_map(|k| ListColumn::from_key(k)) {
            if !out.contains(&c) {
                out.push(c);
            }
        }
        if !out.contains(&ListColumn::Subject) {
            let at = out
                .iter()
                .position(|c| *c == ListColumn::Sender)
                .map(|i| i + 1)
                .unwrap_or(0);
            out.insert(at, ListColumn::Subject);
        }
        out
    }

    pub fn to_keys(columns: &[ListColumn]) -> Vec<String> {
        columns.iter().map(|c| c.key().to_string()).collect()
    }
}

/// 通知可携带的一个操作按钮。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationButton {
    MarkRead,
    Archive,
    Delete,
    Reply,
    Forward,
    Spam,
}

impl NotificationButton {
    pub const ALL: [NotificationButton; 6] = [
        NotificationButton::MarkRead,
        NotificationButton::Archive,
        NotificationButton::Delete,
        NotificationButton::Reply,
        NotificationButton::Forward,
        NotificationButton::Spam,
    ];

    pub fn key(self) -> &'static str {
        match self {
            NotificationButton::MarkRead => "mark_read",
            NotificationButton::Archive => "archive",
            NotificationButton::Delete => "delete",
            NotificationButton::Reply => "reply",
            NotificationButton::Forward => "forward",
            NotificationButton::Spam => "spam",
        }
    }

    pub fn from_key(key: &str) -> Option<NotificationButton> {
        NotificationButton::ALL
            .iter()
            .copied()
            .find(|b| b.key() == key)
    }

    /// 设置页行的中文标签。
    pub fn label(self) -> &'static str {
        match self {
            NotificationButton::MarkRead => "标记为已读",
            NotificationButton::Archive => "归档",
            NotificationButton::Delete => "删除",
            NotificationButton::Reply => "回复",
            NotificationButton::Forward => "转发",
            NotificationButton::Spam => "标记为垃圾邮件",
        }
    }
}

/// 新邮件通知携带的操作按钮集合：六个中最多三个（Windows 通知同样只显示三条）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotificationButtons {
    pub mark_read: bool,
    pub archive: bool,
    pub delete: bool,
    pub reply: bool,
    pub forward: bool,
    pub spam: bool,
}

impl Default for NotificationButtons {
    fn default() -> Self {
        // 默认携带 标记已读 / 归档 / 删除。
        NotificationButtons {
            mark_read: true,
            archive: true,
            delete: true,
            reply: false,
            forward: false,
            spam: false,
        }
    }
}

impl NotificationButtons {
    pub const MAX: usize = 3;

    /// 全关集合（[`Self::from_list`] 的解析起点）。
    pub const NONE: Self = Self {
        mark_read: false,
        archive: false,
        delete: false,
        reply: false,
        forward: false,
        spam: false,
    };

    pub fn get(self, button: NotificationButton) -> bool {
        match button {
            NotificationButton::MarkRead => self.mark_read,
            NotificationButton::Archive => self.archive,
            NotificationButton::Delete => self.delete,
            NotificationButton::Reply => self.reply,
            NotificationButton::Forward => self.forward,
            NotificationButton::Spam => self.spam,
        }
    }

    pub fn set(&mut self, button: NotificationButton, on: bool) {
        match button {
            NotificationButton::MarkRead => self.mark_read = on,
            NotificationButton::Archive => self.archive = on,
            NotificationButton::Delete => self.delete = on,
            NotificationButton::Reply => self.reply = on,
            NotificationButton::Forward => self.forward = on,
            NotificationButton::Spam => self.spam = on,
        }
    }

    pub fn count(self) -> usize {
        NotificationButton::ALL
            .into_iter()
            .filter(|b| self.get(*b))
            .count()
    }

    /// 集已满，不能再开启下一个按钮。
    pub fn full(self) -> bool {
        self.count() >= Self::MAX
    }

    /// 某按钮的开关行当前是否可操作：已开启的随时可关；未开启的需未满员。
    pub fn row_sensitive(self, button: NotificationButton) -> bool {
        self.get(button) || !self.full()
    }

    /// 从保存的 key 列表还原（未知名跳过，超过 3 个按 ALL 顺序截断）。
    pub fn from_list(names: &[String]) -> Self {
        let mut b = Self::NONE;
        for button in NotificationButton::ALL {
            if !b.full() && names.iter().any(|n| n == button.key()) {
                b.set(button, true);
            }
        }
        b
    }

    pub fn to_list(self) -> Vec<String> {
        NotificationButton::ALL
            .into_iter()
            .filter(|b| self.get(*b))
            .map(|b| b.key().to_string())
            .collect()
    }
}
