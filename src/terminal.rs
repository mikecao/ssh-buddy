use crate::{BG, MINT, backend::TerminalInput, key};
use gpui::{prelude::*, *};
use std::sync::mpsc::Sender;

pub struct Terminal {
    pub parser: vt100::Parser,
    pub input: Sender<TerminalInput>,
    pub focus: FocusHandle,
}

const FG: u32 = 0xd2dbe1;
const SURFACE: u32 = 0x0b0f13;
const ANSI: [u32; 16] = [
    0x20242a, 0xd66b72, 0x85bc77, 0xd8b86c, 0x7b9cdb, 0xb98ed3, 0x6cbabf, 0xc2c8cf, 0x737e89,
    0xff8791, 0xa7dd92, 0xf5d788, 0x98bcff, 0xd9aaff, 0x91e0df, 0xf1f4f5,
];

fn color(value: vt100::Color, default: u32) -> u32 {
    match value {
        vt100::Color::Default => default,
        vt100::Color::Rgb(r, g, b) => u32::from_be_bytes([0, r, g, b]),
        vt100::Color::Idx(n @ 0..=15) => ANSI[n as usize],
        vt100::Color::Idx(n @ 16..=231) => {
            let levels = [0, 95, 135, 175, 215, 255];
            let i = usize::from(n - 16);
            u32::from_be_bytes([0, levels[i / 36], levels[i / 6 % 6], levels[i % 6]])
        }
        vt100::Color::Idx(n) => (8 + u32::from(n - 232) * 10) * 0x010101,
    }
}

#[derive(PartialEq, Eq)]
struct Attributes {
    fg: u32,
    bg: u32,
    bold: bool,
    italic: bool,
    underline: bool,
}
impl Attributes {
    fn from_cell(cell: &vt100::Cell) -> Self {
        let mut fg = color(cell.fgcolor(), FG);
        let mut bg = color(cell.bgcolor(), SURFACE);
        if cell.inverse() {
            std::mem::swap(&mut fg, &mut bg)
        }
        Self {
            fg,
            bg,
            bold: cell.bold(),
            italic: cell.italic(),
            underline: cell.underline(),
        }
    }
}
fn line(screen: &vt100::Screen, row: u16, cols: u16, cell_width: Pixels) -> Div {
    let mut line = div()
        .relative()
        .flex()
        .flex_shrink_0()
        .h(px(15.))
        .line_height(px(15.))
        .whitespace_nowrap();
    let mut col = 0;
    while col < cols {
        let start = col;
        let Some(first) = screen.cell(row, col) else {
            break;
        };
        let attr = Attributes::from_cell(first);
        let mut text = String::new();
        while col < cols {
            let Some(cell) = screen.cell(row, col) else {
                break;
            };
            if col != start && attr != Attributes::from_cell(cell) {
                break;
            }
            if !cell.is_wide_continuation() {
                if cell.has_contents() {
                    text.push_str(&cell.contents())
                } else {
                    text.push(' ')
                }
            }
            col += 1;
        }
        if col == cols && attr.bg == SURFACE && !attr.underline {
            text.truncate(text.trim_end_matches(' ').len());
            if text.is_empty() {
                break;
            }
        }
        line = line.child(
            div()
                .flex_shrink_0()
                .w(cell_width * f32::from(col - start))
                .bg(rgb(attr.bg))
                .text_color(rgb(attr.fg))
                .when(attr.bold, |el| el.font_weight(FontWeight::BOLD))
                .when(attr.italic, |el| el.italic())
                .when(attr.underline, |el| el.underline())
                .child(text),
        );
    }
    let (r, c) = screen.cursor_position();
    if r == row && screen.scrollback() == 0 && !screen.hide_cursor() {
        line = line.child(
            div()
                .absolute()
                .left(cell_width * f32::from(c))
                .bottom_0()
                .w(cell_width)
                .h(px(2.))
                .bg(rgb(MINT)),
        )
    }
    line
}

impl Render for Terminal {
    fn render(&mut self, _: &mut Window, c: &mut Context<Self>) -> impl IntoElement {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let font_id = c.text_system().resolve_font(&font("JetBrains Mono"));
        let cell_width = c
            .text_system()
            .advance(font_id, px(12.), 'M')
            .map(|v| v.width)
            .unwrap_or(px(7.2));
        let view = c.weak_entity();
        div().bg(rgb(BG)).p_1().flex_1().min_h_0().flex().child(
            div()
                .id("terminal")
                .relative()
                .size_full()
                .overflow_hidden()
                .flex()
                .flex_col()
                .bg(rgb(SURFACE))
                .track_focus(&self.focus)
                .on_mouse_down(MouseButton::Left, c.listener(|s, _, w, _| s.focus.focus(w)))
                .on_key_down(c.listener(|s, e: &KeyDownEvent, _, cx| {
                    let k = &e.keystroke;
                    if k.modifiers.shift && matches!(k.key.as_str(), "pageup" | "pagedown") {
                        let screen = s.parser.screen();
                        let offset = screen.scrollback();
                        let step = usize::from(screen.size().0);
                        s.parser.set_scrollback(if k.key == "pageup" {
                            offset + step
                        } else {
                            offset.saturating_sub(step)
                        });
                    } else if let Some(bytes) = key(k, cx) {
                        s.parser.set_scrollback(0);
                        let _ = s.input.send(TerminalInput::Keys(bytes));
                    } else {
                        return;
                    }
                    cx.notify();
                    cx.stop_propagation();
                }))
                .child(
                    canvas(
                        move |bounds, _, cx| {
                            let measured = (
                                (bounds.size.height / px(15.)).floor().clamp(1., 500.) as u16,
                                (bounds.size.width / cell_width).floor().clamp(2., 1000.) as u16,
                            );
                            if measured != (rows, cols) {
                                let _ = view.update(cx, |s, c| {
                                    s.parser.set_size(measured.0, measured.1);
                                    let _ = s.input.send(TerminalInput::Resize(measured));
                                    c.notify()
                                });
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
                .children((0..rows).map(|r| line(screen, r, cols, cell_width))),
        )
    }
}
