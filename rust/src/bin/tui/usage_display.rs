use super::{
    graphics::{Icon, IconKind, Scene},
    view,
};
use crossterm::event::{MouseEvent, MouseEventKind};
use herdr_trackr::usage::{UsageStatus, UsageWindow, UsageWindowKind};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::Color,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

struct Region {
    rect: Rect,
    start: usize,
    end: usize,
}

#[derive(Default)]
pub(super) struct State {
    pub scene: Scene,
    regions: Vec<Region>,
    hovered: Option<usize>,
    pointer: Option<Position>,
    tooltip: Rect,
    scroll: u16,
    max_scroll: u16,
}

fn threshold(status: &UsageStatus, window: &UsageWindow) -> Option<u8> {
    match window.window {
        UsageWindowKind::FiveHour => Some(status.policy.five_hour_percent),
        UsageWindowKind::Weekly => Some(status.policy.weekly_percent),
        UsageWindowKind::Other => None,
    }
}

fn label(window: &UsageWindow) -> &str {
    match window.window {
        UsageWindowKind::FiveHour => "5h",
        UsageWindowKind::Weekly => "Weekly",
        UsageWindowKind::Other => window.window_label.as_deref().unwrap_or("Quota"),
    }
}

fn value(status: &UsageStatus, window: &UsageWindow) -> String {
    match threshold(status, window) {
        Some(limit) => format!(" {:.0}% / {limit}% limit", window.used_percent),
        None => format!(" {:.0}% / 100% quota", window.used_percent),
    }
}

fn group_width(status: &UsageStatus, window: &UsageWindow) -> usize {
    // Label, existing eight-cell loading bar, a gap and two-cell pie, value.
    view::clipped_text(label(window), 14).width() + 12 + value(status, window).width()
}

/// Guarded windows share one display group without changing quota observations.
struct Groups<'a> {
    windows: &'a [UsageWindow],
    // First occurrence fixes display order; the highest usage supplies the suite.
    guarded: [Option<(usize, usize)>; 2],
}

impl<'a> Groups<'a> {
    fn new(windows: &'a [UsageWindow]) -> Self {
        let mut groups = Self {
            windows,
            guarded: [None; 2],
        };
        for (index, window) in windows.iter().enumerate() {
            let slot = match window.window {
                UsageWindowKind::FiveHour => 0,
                UsageWindowKind::Weekly => 1,
                UsageWindowKind::Other => continue,
            };
            match &mut groups.guarded[slot] {
                Some((_, most_used)) => {
                    if window.used_percent > windows[*most_used].used_percent {
                        *most_used = index;
                    }
                }
                group @ None => *group = Some((index, index)),
            }
        }
        groups
    }

    fn iter(&self) -> impl Iterator<Item = (usize, &'a UsageWindow)> + '_ {
        self.windows
            .iter()
            .enumerate()
            .filter_map(|(index, window)| {
                let group = match window.window {
                    UsageWindowKind::FiveHour => self.guarded[0],
                    UsageWindowKind::Weekly => self.guarded[1],
                    UsageWindowKind::Other => {
                        return (!window.is_codex_monthly_plan()).then_some((index, window));
                    }
                };
                let (first, most_used) = group?;
                (index == first).then(|| (most_used, &self.windows[most_used]))
            })
    }
}

fn layout(status: &UsageStatus, groups: &Groups<'_>, available: u16) -> (usize, u16) {
    if !status.policy.enabled || available == 0 {
        return (0, 0);
    }
    let total = groups.iter().count();
    if total == 0 {
        return (0, available.min(18));
    }
    let mut width = 0;
    let mut count = 0;
    for (_, window) in groups.iter() {
        let next = width + usize::from(count > 0) * 3 + group_width(status, window);
        let remaining = total - count - 1;
        let reserve = if remaining > 0 {
            format!(" +{remaining}").width()
        } else {
            0
        };
        if next + reserve > usize::from(available) {
            break;
        }
        width = next;
        count += 1;
    }
    if count < total {
        width += if count == 0 {
            format!("Usage +{total}").width()
        } else {
            format!(" +{}", total - count).width()
        };
    }
    (count, width.min(usize::from(available)) as u16)
}

/// Width reserved at the right of the existing one-line summary.
pub(super) fn width(status: &UsageStatus, available: u16) -> u16 {
    layout(status, &Groups::new(&status.windows), available).1
}

impl State {
    pub fn clear(&mut self) {
        self.regions.clear();
        self.hovered = None;
        self.pointer = None;
        self.tooltip = Rect::default();
        self.scroll = 0;
        self.scene.reset(false);
    }

    /// Hover is display-only; no quota click action or parallel execution state.
    pub fn mouse(&mut self, event: MouseEvent) -> bool {
        let position = Position::new(event.column, event.row);
        let next = self
            .regions
            .iter()
            .position(|region| region.rect.contains(position));
        let in_tooltip = self.hovered.is_some() && self.tooltip.contains(position);
        match event.kind {
            MouseEventKind::Moved => {
                if in_tooltip {
                    return false;
                }
                self.pointer = Some(position); // Keep a scrollable tip still while the mouse is inside it.
                let changed = self.hovered != next;
                self.hovered = next;
                if changed {
                    self.scroll = 0;
                }
                changed
            }
            MouseEventKind::Down(_) | MouseEventKind::Up(_) | MouseEventKind::Drag(_)
                if in_tooltip =>
            {
                true
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp
                if next.is_some() || in_tooltip =>
            {
                if event.kind == MouseEventKind::ScrollDown {
                    self.scroll = self.scroll.saturating_add(3).min(self.max_scroll);
                } else {
                    self.scroll = self.scroll.saturating_sub(3);
                }
                true
            }
            _ => false,
        }
    }

    /// Draw in an exactly `width(status, available)`-wide, one-row rectangle.
    pub fn draw(
        &mut self,
        frame: &mut Frame,
        status: &UsageStatus,
        area: Rect,
        header: &mut Scene,
        now: u64,
    ) {
        self.regions.clear();
        if area.is_empty() || !status.policy.enabled {
            self.clear();
            return;
        }
        let groups = Groups::new(&status.windows);
        let total = groups.iter().count();
        let (count, _) = layout(status, &groups, area.width);
        let mut x = area.x;
        for (index, (_, window)) in groups.iter().take(count).enumerate() {
            if index > 0 {
                frame.render_widget(
                    Paragraph::new(Span::styled(" │ ", view::normal().fg(Color::DarkGray))),
                    Rect::new(x, area.y, 3, 1),
                );
                x += 3;
            }
            let group_start = x;
            let name = view::clipped_text(label(window), 14);
            let name_width = name.width() as u16;
            let limit = threshold(status, window);
            let used = (window.used_percent.clamp(0.0, 100.0) * 8.0 / 100.0).round() as usize;
            let marker = limit.map(|limit| {
                ((f64::from(limit) * 8.0 / 100.0).ceil() as usize)
                    .saturating_sub(1)
                    .min(7)
            });
            let ink = if window.blocking {
                view::RED
            } else {
                view::MAUVE
            };
            let mut spans = vec![Span::styled(
                format!("{name} "),
                view::normal().fg(view::MUTED),
            )];
            for cell in 0..8 {
                spans.push(Span::styled(
                    if marker == Some(cell) { "│" } else { "━" },
                    view::normal().fg(if marker == Some(cell) {
                        Color::White
                    } else if cell < used {
                        ink
                    } else {
                        Color::DarkGray
                    }),
                ));
            }
            let elapsed = window
                .elapsed_fraction(now)
                .map(|fraction| (fraction * 100.0).round() as u8);
            let pie = Rect::new(x + name_width + 10, area.y, 2, 1);
            let fallback = match elapsed {
                None => "○ ",
                Some(0..=24) => "○ ",
                Some(25..=49) => "◔ ",
                Some(50..=74) => "◑ ",
                Some(75..=99) => "◕ ",
                Some(_) => "● ",
            };
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                if header.enabled { "  " } else { fallback },
                view::normal().fg(Color::White),
            ));
            spans.push(Span::styled(
                value(status, window),
                view::normal().fg(view::MUTED),
            ));
            let group_width = group_width(status, window) as u16;
            frame.render_widget(
                Paragraph::new(Line::from(spans)),
                Rect::new(x, area.y, group_width, 1),
            );
            if header.enabled {
                header.icons.push(Icon {
                    heading: false,
                    rect: pie,
                    kind: IconKind::UsagePie(elapsed),
                    color: Color::White,
                    background: Color::Reset,
                    gradient: None,
                });
            }
            x += group_width;
            self.regions.push(Region {
                rect: Rect::new(group_start, area.y, group_width, 1),
                start: index,
                end: index + 1,
            });
        }
        if count < total || total == 0 {
            let text = if total == 0 {
                "Usage unavailable".into()
            } else if count == 0 {
                format!("Usage +{total}")
            } else {
                format!(" +{}", total - count)
            };
            let rect = Rect::new(x, area.y, area.right().saturating_sub(x), 1);
            frame.render_widget(
                Paragraph::new(Span::styled(text, view::normal().fg(view::MUTED))),
                rect,
            );
            self.regions.push(Region {
                rect,
                start: count,
                end: total,
            });
        }
        // Recompute after resizing or a fresh report; stale region indices never
        // select a different provider accidentally when the pointer moved out.
        if let Some(pointer) = self.pointer {
            if !self.tooltip.contains(pointer) {
                self.hovered = self
                    .regions
                    .iter()
                    .position(|region| region.rect.contains(pointer));
            }
        }
    }

    /// The shared hover renderer keeps usage text in the terminal font.
    pub fn draw_tooltip(
        &mut self,
        frame: &mut Frame,
        status: &UsageStatus,
        enabled: bool,
        now: u64,
    ) -> Rect {
        self.scene.reset(enabled);
        self.tooltip = Rect::default();
        let Some(region) = self.hovered.and_then(|index| self.regions.get(index)) else {
            return Rect::default();
        };
        let mut lines = Vec::new();
        let groups = Groups::new(&status.windows);
        for (representative, group) in groups.iter().take(region.end).skip(region.start) {
            if !lines.is_empty() {
                lines.push(Line::raw(""));
            }
            lines.push(Line::raw(format!("{} usage", label(group))));
            let windows = status
                .windows
                .iter()
                .enumerate()
                .filter_map(move |(index, window)| {
                    let included = if group.window == UsageWindowKind::Other {
                        index == representative
                    } else {
                        window.window == group.window
                    };
                    included.then_some(window)
                });
            let multiple = windows.clone().nth(1).is_some();
            for (index, window) in windows.enumerate() {
                if index > 0 {
                    lines.push(Line::raw(""));
                }
                let provider = provider_name(&window.provider);
                let amount = value(status, window);
                lines.push(Line::raw(if multiple {
                    let account = window.account.get(..8).unwrap_or(&window.account);
                    format!("{provider} account {account} · {}", amount.trim())
                } else {
                    format!("{provider} · {}", amount.trim())
                }));
                if let Some(bucket) = &window.limit_label {
                    lines.push(Line::raw(bucket.clone()));
                }
                lines.push(Line::raw(reset_description(window, now)));
                if window.elapsed_fraction(now).is_none() {
                    lines.push(Line::raw(
                        "Can't show progress without a known reset interval.",
                    ));
                }
                if window.window == UsageWindowKind::Other {
                    lines.push(Line::raw("No pause limit set for this window."));
                }
            }
        }
        if let Some(error) = &status.error {
            lines.push(Line::raw(error.clone()));
        }
        if lines.is_empty() {
            lines.push(Line::raw("Provider quota unavailable."));
        }
        let (rect, maximum) =
            view::hover_box(frame, view::hover_anchor(region.rect, self.pointer), lines, &mut self.scroll, &mut self.scene);
        self.max_scroll = maximum;
        self.tooltip = rect;
        rect
    }
}

fn provider_name(provider: &str) -> &str {
    match provider {
        "openai-codex" => "Codex",
        "anthropic" => "Claude",
        "google-gemini-cli" => "Gemini",
        other => other,
    }
}

fn reset_description(window: &UsageWindow, now: u64) -> String {
    let verb = window.reset_label.as_deref().unwrap_or("Resets");
    match window.reset_at_ms {
        None => "Reset time unknown.".into(),
        Some(reset) if reset <= now => "Reset due. Waiting for a provider update.".into(),
        Some(reset) => {
            let minutes = (reset - now).div_ceil(60_000);
            let days = minutes / (24 * 60);
            let hours = minutes / 60 % 24;
            let minutes = minutes % 60;
            let remaining = if days > 0 {
                format!("{days}d {hours}h {minutes}m")
            } else if hours > 0 {
                format!("{hours}h {minutes}m")
            } else {
                format!("{minutes}m")
            };
            format!("{verb} in {remaining}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::{Terminal, backend::TestBackend};

    fn window(kind: UsageWindowKind, used_percent: f64, name: &str) -> UsageWindow {
        UsageWindow {
            provider: name.into(),
            account: name.into(),
            scope: name.into(),
            window: kind,
            used_percent,
            reset_at_ms: None,
            duration_ms: None,
            window_label: None,
            limit_label: None,
            reset_label: None,
            observed_at_ms: 0,
            blocking: false,
        }
    }

    fn text(terminal: &Terminal<TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn codex_monthly_plan_does_not_consume_header_or_overflow_space() {
        let mut monthly = window(UsageWindowKind::Other, 100.0, "openai-codex");
        monthly.scope = "0ebae7986b31e02b612db6e4f6de3e87ae302555c19d24cdec31e89657cfc4ab".into();
        monthly.duration_ms = Some(2_592_000_000);
        monthly.window_label = Some("30 days".into());
        let mut status = UsageStatus::default();
        let empty_width = width(&status, 100);
        status.windows.push(monthly.clone());
        assert_eq!(width(&status, 100), empty_width);

        let mut scoped = monthly.clone();
        scoped.scope = "independent".into();
        scoped.used_percent = 42.0;
        let mut other_provider = monthly.clone();
        other_provider.provider = "another-provider".into();
        other_provider.used_percent = 37.0;
        let mut daily = monthly;
        daily.duration_ms = Some(86_400_000);
        daily.window_label = Some("Daily".into());
        daily.used_percent = 7.0;
        status.windows.extend([
            window(UsageWindowKind::Weekly, 63.0, "openai-codex"),
            window(UsageWindowKind::FiveHour, 21.0, "openai-codex"),
            scoped,
            other_provider,
            daily,
        ]);
        let summary = |available| {
            let mut terminal = Terminal::new(TestBackend::new(available, 1)).unwrap();
            terminal
                .draw(|frame| {
                    State::default().draw(
                        frame,
                        &status,
                        Rect::new(0, 0, width(&status, available), 1),
                        &mut Scene::default(),
                        0,
                    );
                })
                .unwrap();
            text(&terminal)
        };
        let compact = summary(45);
        assert!(compact.contains("Weekly") && compact.contains("63%"));
        assert!(compact.contains("+4"));
        assert!(!compact.contains("30 days"));
        let full = summary(240);
        assert_eq!(full.matches("30 days").count(), 2);
        assert!(full.contains("42%") && full.contains("37%"));
        assert!(full.contains("Daily") && full.contains("5h"));
    }

    #[test]
    fn guarded_groups_show_max_usage_and_keep_all_hover_and_overflow_details() {
        let mut status = UsageStatus::default();
        status.policy.enabled = true;
        status.windows = vec![
            window(UsageWindowKind::Weekly, 23.0, "weekly-low"),
            window(UsageWindowKind::FiveHour, 12.0, "five-low"),
            window(UsageWindowKind::Weekly, 92.0, "weekly-high"),
            window(UsageWindowKind::FiveHour, 61.0, "five-high"),
        ];
        let mut state = State::default();
        let mut header = Scene::default();
        let mut terminal = Terminal::new(TestBackend::new(160, 30)).unwrap();
        terminal
            .draw(|frame| {
                state.draw(
                    frame,
                    &status,
                    Rect::new(0, 0, width(&status, 160), 1),
                    &mut header,
                    0,
                );
            })
            .unwrap();
        let summary = text(&terminal);
        assert_eq!(summary.matches("Weekly").count(), 1);
        assert_eq!(summary.matches("5h").count(), 1);
        assert!(summary.contains("92%"));
        assert!(summary.contains("61%"));
        assert!(!summary.contains("23%"));
        assert!(!summary.contains("12%"));

        // Every part of the weekly suite has the same complete account details.
        let weekly = state.regions[0].rect;
        for column in weekly.x..weekly.right() {
            state.mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column,
                row: weekly.y,
                modifiers: KeyModifiers::NONE,
            });
            terminal
                .draw(|frame| {
                    state.draw(
                        frame,
                        &status,
                        Rect::new(0, 0, width(&status, 160), 1),
                        &mut header,
                        0,
                    );
                    state.draw_tooltip(frame, &status, false, 0);
                })
                .unwrap();
            let tooltip = text(&terminal);
            assert_eq!(tooltip.matches("Weekly usage").count(), 1);
            assert_eq!(tooltip.matches(" account ").count(), 2);
            assert!(tooltip.contains("weekly-low"));
            assert!(tooltip.contains("weekly-high"));
            assert!(tooltip.contains("23%"));
            assert!(tooltip.contains("92%"));
            assert!(!tooltip.contains("five-low"));
        }

        state.clear();
        terminal
            .draw(|frame| {
                state.draw(
                    frame,
                    &status,
                    Rect::new(0, 0, width(&status, 45), 1),
                    &mut header,
                    0,
                );
            })
            .unwrap();
        let compact = text(&terminal);
        assert!(compact.contains("Weekly"));
        assert!(compact.contains("+1"));
        assert!(!compact.contains("5h"));
        let overflow = state.regions.last().unwrap().rect;
        state.mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: overflow.x,
            row: overflow.y,
            modifiers: KeyModifiers::NONE,
        });
        terminal
            .draw(|frame| {
                state.draw(
                    frame,
                    &status,
                    Rect::new(0, 0, width(&status, 45), 1),
                    &mut header,
                    0,
                );
                state.draw_tooltip(frame, &status, false, 0);
            })
            .unwrap();
        let tooltip = text(&terminal);
        assert!(tooltip.contains("five-low"));
        assert!(tooltip.contains("five-high"));
        assert!(tooltip.contains("12%"));
        assert!(tooltip.contains("61%"));
        assert!(!tooltip.contains("weekly-low"));
    }
}
