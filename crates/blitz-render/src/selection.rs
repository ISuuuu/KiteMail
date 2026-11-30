//! Blitz 离屏文档的文本索引与选区计算（文档坐标，CSS px）。

use std::fmt;

use blitz_dom::node::TextBrush;
use blitz_dom::{BaseDocument, NodeId};
use parley::{Affinity, Cursor, Layout, Selection};

/// 选区高亮矩形（文档坐标，CSS px，与滚动和 DPI 无关）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SelectionRect {
    /// 左边缘。
    pub x: f32,
    /// 上边缘。
    pub y: f32,
    /// 宽度。
    pub width: f32,
    /// 高度。
    pub height: f32,
}

/// 一次选区计算的结果：选中文本与高亮矩形集合。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TextSelection {
    /// 选中的纯文本（跨块之间以 `\n` 分隔，已过滤内联盒占位符）。
    pub text: String,
    /// 高亮矩形列表（文档坐标，CSS px）。
    pub rects: Vec<SelectionRect>,
}

impl TextSelection {
    /// 当前是否没有选中任何有效文本。
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

/// 单个内联根元素的文本布局快照。
#[derive(Clone)]
struct TextBlock {
    /// 内容区左上角 X（文档坐标，CSS px）。
    origin_x: f64,
    /// 内容区左上角 Y（文档坐标，CSS px）。
    origin_y: f64,
    /// 布局内部使用的缩放因子（物理像素 / CSS px）。
    scale: f64,
    /// 块包围盒（文档坐标，CSS px）。
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
    /// 完整的内联文本（与 `layout` 的字节索引一致）。
    text: String,
    /// Parley 排版结果。
    layout: Layout<TextBrush>,
}

impl TextBlock {
    /// 把文档 CSS 坐标换算成 Parley 布局局部坐标（物理像素）。
    fn to_local(&self, x: f32, y: f32) -> (f32, f32) {
        let lx = ((x as f64 - self.origin_x) * self.scale) as f32;
        let ly = ((y as f64 - self.origin_y) * self.scale) as f32;
        (lx, ly)
    }

    /// 把选区里的文本与高亮矩形追加到输出。
    fn append_selection(
        &self,
        sel: &Selection,
        out_text: &mut String,
        out_rects: &mut Vec<SelectionRect>,
    ) {
        if sel.is_collapsed() {
            return;
        }
        let range = sel.text_range();
        let slice = self.text.get(range.start..range.end).unwrap_or("");
        let cleaned = clean_inline_text(slice);
        if cleaned.is_empty() {
            return;
        }
        if !out_text.is_empty() {
            out_text.push('\n');
        }
        out_text.push_str(&cleaned);

        sel.geometry_with(&self.layout, |bbox, _| {
            let x = (self.origin_x + bbox.x0 as f64 / self.scale) as f32;
            let y = (self.origin_y + bbox.y0 as f64 / self.scale) as f32;
            let width = ((bbox.x1 - bbox.x0) as f64 / self.scale) as f32;
            let height = ((bbox.y1 - bbox.y0) as f64 / self.scale) as f32;
            if width > 0.0 && height > 0.0 {
                out_rects.push(SelectionRect {
                    x,
                    y,
                    width,
                    height,
                });
            }
        });
    }

    /// 全选本块。
    fn full_selection(&self) -> Selection {
        let start = Cursor::from_byte_index(&self.layout, 0, Affinity::Downstream);
        let end = Cursor::from_byte_index(&self.layout, self.text.len(), Affinity::Upstream);
        Selection::new(start, end)
    }
}

/// 文档中所有可选择文本块的索引（按 DOM 阅读顺序排列）。
#[derive(Clone, Default)]
pub struct TextIndex {
    blocks: Vec<TextBlock>,
}

impl fmt::Debug for TextIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextIndex")
            .field("block_count", &self.blocks.len())
            .finish()
    }
}

impl TextIndex {
    /// 从已排版的 `BaseDocument` 按 DOM 前序遍历收集所有内联文本块。
    pub(crate) fn collect(document: &BaseDocument) -> Self {
        let mut blocks = Vec::new();
        let root_id = document.root_node().id;
        collect_node(document, root_id, &mut blocks);
        Self { blocks }
    }

    /// 文档中是否包含任何可选择的文本块。
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// 计算从 `(start_x, start_y)` 到 `(end_x, end_y)`（文档 CSS px）的选区。
    pub fn select_range(
        &self,
        start_x: f32,
        start_y: f32,
        end_x: f32,
        end_y: f32,
    ) -> TextSelection {
        if self.blocks.is_empty() {
            return TextSelection::default();
        }
        let Some(start_idx) = self.hit_block(start_x, start_y) else {
            return TextSelection::default();
        };
        let Some(end_idx) = self.hit_block(end_x, end_y) else {
            return TextSelection::default();
        };

        let mut text = String::new();
        let mut rects = Vec::new();

        if start_idx == end_idx {
            let block = &self.blocks[start_idx];
            let (lx0, ly0) = block.to_local(start_x, start_y);
            let (lx1, ly1) = block.to_local(end_x, end_y);
            let sel = Selection::from_point(&block.layout, lx0, ly0).extend_to_point(
                &block.layout,
                lx1,
                ly1,
            );
            block.append_selection(&sel, &mut text, &mut rects);
            return TextSelection { text, rects };
        }

        // 规范化起止块顺序，使 a_idx < b_idx。
        let ((a_idx, ax, ay), (b_idx, bx, by)) = if start_idx < end_idx {
            ((start_idx, start_x, start_y), (end_idx, end_x, end_y))
        } else {
            ((end_idx, end_x, end_y), (start_idx, start_x, start_y))
        };

        // 起始块：从 (ax, ay) 到块尾。
        let first = &self.blocks[a_idx];
        let (lax, lay) = first.to_local(ax, ay);
        let first_sel = Selection::new(
            Cursor::from_point(&first.layout, lax, lay),
            Cursor::from_byte_index(&first.layout, first.text.len(), Affinity::Upstream),
        );
        first.append_selection(&first_sel, &mut text, &mut rects);

        // 中间块：整块全选。
        for block in &self.blocks[(a_idx + 1)..b_idx] {
            let sel = block.full_selection();
            block.append_selection(&sel, &mut text, &mut rects);
        }

        // 结束块：从块首到 (bx, by)。
        let last = &self.blocks[b_idx];
        let (lbx, lby) = last.to_local(bx, by);
        let last_sel = Selection::new(
            Cursor::from_byte_index(&last.layout, 0, Affinity::Downstream),
            Cursor::from_point(&last.layout, lbx, lby),
        );
        last.append_selection(&last_sel, &mut text, &mut rects);

        TextSelection { text, rects }
    }

    /// 选中 `(x, y)` 处的单词（双击）。
    pub fn select_word(&self, x: f32, y: f32) -> TextSelection {
        let Some(idx) = self.hit_block(x, y) else {
            return TextSelection::default();
        };
        let block = &self.blocks[idx];
        let (lx, ly) = block.to_local(x, y);
        let sel = Selection::word_from_point(&block.layout, lx, ly);
        let mut text = String::new();
        let mut rects = Vec::new();
        block.append_selection(&sel, &mut text, &mut rects);
        TextSelection { text, rects }
    }

    /// 选中 `(x, y)` 处的整行（三击）。
    pub fn select_line(&self, x: f32, y: f32) -> TextSelection {
        let Some(idx) = self.hit_block(x, y) else {
            return TextSelection::default();
        };
        let block = &self.blocks[idx];
        let (lx, ly) = block.to_local(x, y);
        let sel = Selection::line_from_point(&block.layout, lx, ly);
        let mut text = String::new();
        let mut rects = Vec::new();
        block.append_selection(&sel, &mut text, &mut rects);
        TextSelection { text, rects }
    }

    /// 全选文档中的所有文本。
    pub fn select_all(&self) -> TextSelection {
        let mut text = String::new();
        let mut rects = Vec::new();
        for block in &self.blocks {
            let sel = block.full_selection();
            block.append_selection(&sel, &mut text, &mut rects);
        }
        TextSelection { text, rects }
    }

    /// 找到包含 `(x, y)` 的块；若落在留白处则找距离最近的块。
    fn hit_block(&self, x: f32, y: f32) -> Option<usize> {
        let mut direct_hit: Option<(usize, f32)> = None;
        for (i, b) in self.blocks.iter().enumerate() {
            if x >= b.left && x <= b.right && y >= b.top && y <= b.bottom {
                let area = (b.right - b.left).max(0.0) * (b.bottom - b.top).max(0.0);
                if direct_hit.is_none_or(|(_, best_area)| area < best_area) {
                    direct_hit = Some((i, area));
                }
            }
        }
        if let Some((idx, _)) = direct_hit {
            return Some(idx);
        }

        let mut best: Option<(usize, f32, f32)> = None;
        for (i, b) in self.blocks.iter().enumerate() {
            let dy = if y < b.top {
                b.top - y
            } else if y > b.bottom {
                y - b.bottom
            } else {
                0.0
            };
            let dx = if x < b.left {
                b.left - x
            } else if x > b.right {
                x - b.right
            } else {
                0.0
            };
            let replace = match best {
                None => true,
                Some((_, best_dy, best_dx)) => dy < best_dy || (dy == best_dy && dx < best_dx),
            };
            if replace {
                best = Some((i, dy, dx));
            }
        }
        best.map(|(idx, _, _)| idx)
    }
}

fn collect_node(document: &BaseDocument, node_id: NodeId, out: &mut Vec<TextBlock>) {
    let Some(node) = document.get_node(node_id) else {
        return;
    };

    if node.flags.is_inline_root() {
        if let Some(text_layout) = node
            .element_data()
            .and_then(|el| el.inline_layout_data.as_deref())
        {
            let scale = text_layout.layout.scale() as f64;
            if scale.is_finite() && scale > 0.0 && !clean_inline_text(&text_layout.text).is_empty()
            {
                let origin = node.absolute_position(0.0, 0.0);
                let padding_border = node.final_layout().padding + node.final_layout().border;
                let subpixel = text_layout.content_box_subpixel_offset;
                let origin_x = origin.x as f64 + padding_border.left as f64 + subpixel.x as f64;
                let origin_y = origin.y as f64
                    + padding_border.top as f64
                    + subpixel.y as f64
                    + text_layout.block_offset as f64;
                let width = text_layout.layout.full_width() as f64 / scale;
                let height = text_layout.layout.height() as f64 / scale;
                if height > 0.0 {
                    out.push(TextBlock {
                        origin_x,
                        origin_y,
                        scale,
                        left: origin_x as f32,
                        top: origin_y as f32,
                        right: (origin_x + width.max(1.0)) as f32,
                        bottom: (origin_y + height) as f32,
                        text: text_layout.text.clone(),
                        layout: text_layout.layout.clone(),
                    });
                }
            }
        }
    }

    for &child_id in &node.children {
        collect_node(document, child_id, out);
    }
}

/// 去掉 Parley 内联盒占位符 `\u{FFFC}`。
fn clean_inline_text(raw: &str) -> String {
    if !raw.contains('\u{FFFC}') {
        return raw.to_owned();
    }
    raw.chars().filter(|&ch| ch != '\u{FFFC}').collect()
}

#[cfg(test)]
mod tests {
    use crate::{render, RenderLimits, RenderRequest, ViewportSpec};

    fn render_sample(html: &str) -> crate::RenderOutput {
        render(&RenderRequest {
            html: html.to_owned(),
            viewport: ViewportSpec {
                width: 600,
                height: 400,
                scale_factor: 1.0,
                ..Default::default()
            },
            images: Vec::new(),
            limits: RenderLimits::default(),
        })
        .expect("render sample html")
    }

    #[test]
    fn select_all_and_range_across_blocks() {
        let output = render_sample("<p>Hello world</p><p>Second paragraph</p>");
        let all = output.text_index.select_all();
        assert_eq!(all.text, "Hello world\nSecond paragraph");
        assert!(!all.rects.is_empty());
        for rect in &all.rects {
            assert!(rect.width > 0.0);
            assert!(rect.height > 0.0);
        }

        let first_rect = all.rects.first().unwrap();
        let last_rect = all.rects.last().unwrap();

        let forward = output.text_index.select_range(
            first_rect.x + 1.0,
            first_rect.y + first_rect.height * 0.5,
            last_rect.x + last_rect.width - 1.0,
            last_rect.y + last_rect.height * 0.5,
        );
        assert!(forward.text.contains("Hello"));
        assert!(forward.text.contains("Second"));

        let backward = output.text_index.select_range(
            last_rect.x + last_rect.width - 1.0,
            last_rect.y + last_rect.height * 0.5,
            first_rect.x + 1.0,
            first_rect.y + first_rect.height * 0.5,
        );
        assert_eq!(backward.text, forward.text);
    }

    #[test]
    fn select_word_and_line_in_single_block() {
        let output = render_sample("<p>Alpha Beta Gamma</p>");
        let all = output.text_index.select_all();
        let rect = all.rects.first().unwrap();
        let line = output
            .text_index
            .select_line(rect.x + 2.0, rect.y + rect.height * 0.5);
        assert_eq!(line.text, "Alpha Beta Gamma");

        let word = output
            .text_index
            .select_word(rect.x + 2.0, rect.y + rect.height * 0.5);
        assert_eq!(word.text, "Alpha");
    }
}
