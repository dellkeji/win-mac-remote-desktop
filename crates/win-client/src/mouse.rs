//! 鼠标事件调度：把用户的“移动 / 按下 / 松开”原样、按顺序、带最小间隔地发给 Mac。
//!
//! 为什么不能每帧采样按键电平：
//! - 界面是事件驱动重绘的，一帧里可能同时出现“按下 + 松开”，也可能隔几百毫秒才有下一帧；
//!   按电平采样会把快速双击压成一次点击，或者把“松开”拖到鼠标已经移到别处之后，
//!   Mac 收到的就成了“按住 → 拖到另一个图标 → 松开”（两个图标都被框选）。
//! - Mac 端有两条实测约束：移动与按下之间要隔一会儿（否则点桌面藏窗口后再点同位置不认），
//!   按下与松开之间也要隔一会儿（同一时刻的按下 + 松开会被当成没点）。
//!
//! 做法：每个事件按**发生顺序**入队，每条命令带“最早发送时刻”；`pop_due` 只放行已到点的
//! 队首命令，因此顺序永远与用户操作一致，间隔由时刻保证，并且和帧率无关
//! （调用方用 `next_due` 安排下一次唤醒）。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 按下之前必须先有一次移动，且两者至少间隔这么久。
pub const PRESS_DELAY: Duration = Duration::from_millis(30);
/// 按下之后至少保持这么久才发松开。
pub const MIN_HOLD: Duration = Duration::from_millis(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseCmd {
    Move(i32, i32),
    Button { index: usize, pressed: bool },
}

#[derive(Debug)]
struct Queued {
    due: Instant,
    cmd: MouseCmd,
}

#[derive(Debug, Default)]
pub struct MouseScheduler {
    queue: VecDeque<Queued>,
    /// 最近一次入队的指针位置（远端画面坐标）；None = 指针不在画面内。
    last_pos: Option<(i32, i32)>,
    /// 队尾命令的预定时刻；用来保证新命令不会排到它前面。
    last_due: Option<Instant>,
    /// 已入队“按下”、还没入队“松开”的按键。
    down: [bool; 3],
    /// 该按键“按下”命令的预定时刻（用于计算最短保持时间）。
    press_due: [Option<Instant>; 3],
    /// 按下发生在画面之外：到松开为止都不转发。
    blocked: [bool; 3],
}

impl MouseScheduler {
    fn base(&self, now: Instant) -> Instant {
        self.last_due.map_or(now, |due| due.max(now))
    }

    fn push(&mut self, due: Instant, cmd: MouseCmd) {
        self.last_due = Some(due);
        self.queue.push_back(Queued { due, cmd });
    }

    /// 指针位置更新（`None` = 指针不在画面内）。队尾还是没发出的移动时直接改它的坐标，
    /// 避免快速移动时队列越积越长。
    pub fn moved(&mut self, now: Instant, pos: Option<(i32, i32)>) {
        let Some(pos) = pos else {
            self.last_pos = None;
            return;
        };
        if self.last_pos == Some(pos) {
            return;
        }
        self.last_pos = Some(pos);
        if let Some(Queued {
            cmd: MouseCmd::Move(x, y),
            ..
        }) = self.queue.back_mut()
        {
            *x = pos.0;
            *y = pos.1;
            return;
        }
        let due = self.base(now);
        self.push(due, MouseCmd::Move(pos.0, pos.1));
    }

    /// 一次按键事件。`pos` 是事件发生时指针在画面内的坐标，不在画面内为 `None`。
    pub fn button(&mut self, now: Instant, index: usize, pressed: bool, pos: Option<(i32, i32)>) {
        if index >= self.down.len() {
            return;
        }
        if pressed {
            if self.down[index] {
                return;
            }
            let Some(pos) = pos else {
                self.blocked[index] = true;
                return;
            };
            self.blocked[index] = false;
            // 先确保有一次移动（即使位置没变也补一次）：Mac 只认“移动 → 隔一会儿 → 按下”。
            self.last_pos = Some(pos);
            let move_due = if let Some(Queued {
                cmd: MouseCmd::Move(x, y),
                due,
            }) = self.queue.back_mut()
            {
                *x = pos.0;
                *y = pos.1;
                *due
            } else {
                let due = self.base(now);
                self.push(due, MouseCmd::Move(pos.0, pos.1));
                due
            };
            let due = (move_due + PRESS_DELAY).max(now);
            self.push(
                due,
                MouseCmd::Button {
                    index,
                    pressed: true,
                },
            );
            self.down[index] = true;
            self.press_due[index] = Some(due);
        } else {
            if self.blocked[index] {
                self.blocked[index] = false;
                return;
            }
            if !self.down[index] {
                return;
            }
            let hold_until = self.press_due[index].map_or(now, |due| due + MIN_HOLD);
            let due = self.base(now).max(hold_until);
            self.push(
                due,
                MouseCmd::Button {
                    index,
                    pressed: false,
                },
            );
            self.down[index] = false;
            self.press_due[index] = None;
        }
    }

    /// 用 egui 当前的按键电平兜底：丢了“松开”事件（例如窗口失焦、在窗口外松手）时补一个松开，
    /// 并清掉已经松手的屏蔽标记。必须在处理完本帧全部按键事件之后调用。
    pub fn sync_levels(&mut self, now: Instant, levels: [bool; 3]) {
        for (index, &level) in levels.iter().enumerate() {
            if level {
                continue;
            }
            self.blocked[index] = false;
            if self.down[index] {
                self.button(now, index, false, None);
            }
        }
    }

    /// 取出所有已到点的命令（按入队顺序；遇到第一条没到点的就停，保证顺序）。
    pub fn pop_due(&mut self, now: Instant) -> Vec<MouseCmd> {
        let mut out = Vec::new();
        while self.queue.front().is_some_and(|queued| queued.due <= now) {
            if let Some(queued) = self.queue.pop_front() {
                out.push(queued.cmd);
            }
        }
        out
    }

    /// 队首命令的预定时刻；调用方据此安排下一次重绘。
    pub fn next_due(&self) -> Option<Instant> {
        self.queue.front().map(|queued| queued.due)
    }

    /// 丢弃所有排队中的命令并复位状态（失焦、断线、切换连接时）。
    /// 已经发出去的按下由 `SentInputs` 负责抬起。
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    /// 在 `until` 之前（含）每 1ms 推进一次，收集放行的命令及其时刻。
    fn drain(scheduler: &mut MouseScheduler, base: Instant, until_ms: u64) -> Vec<(u64, MouseCmd)> {
        let mut out = Vec::new();
        for t in 0..=until_ms {
            for cmd in scheduler.pop_due(ms(base, t)) {
                out.push((t, cmd));
            }
        }
        out
    }

    fn down(index: usize) -> MouseCmd {
        MouseCmd::Button {
            index,
            pressed: true,
        }
    }

    fn up(index: usize) -> MouseCmd {
        MouseCmd::Button {
            index,
            pressed: false,
        }
    }

    #[test]
    fn single_click_has_move_gap_and_min_hold() {
        let base = Instant::now();
        let mut scheduler = MouseScheduler::default();
        scheduler.button(ms(base, 0), 0, true, Some((100, 200)));
        // 用户 10ms 后就松手了：松开必须等到按下之后 60ms。
        scheduler.button(ms(base, 10), 0, false, Some((100, 200)));
        let sent = drain(&mut scheduler, base, 300);
        assert_eq!(
            sent,
            vec![(0, MouseCmd::Move(100, 200)), (30, down(0)), (90, up(0)),]
        );
    }

    #[test]
    fn fast_double_click_keeps_both_clicks_in_order() {
        // 复现 bug：用户 50ms 按住、100ms 间隔做两次点击，以前第二次被整个吞掉。
        let base = Instant::now();
        let mut scheduler = MouseScheduler::default();
        let pos = Some((500, 400));
        scheduler.button(ms(base, 0), 0, true, pos);
        scheduler.button(ms(base, 50), 0, false, pos);
        scheduler.button(ms(base, 150), 0, true, pos);
        scheduler.button(ms(base, 200), 0, false, pos);
        let sent = drain(&mut scheduler, base, 600);
        let buttons: Vec<MouseCmd> = sent
            .iter()
            .map(|(_, cmd)| *cmd)
            .filter(|cmd| matches!(cmd, MouseCmd::Button { .. }))
            .collect();
        assert_eq!(buttons, vec![down(0), up(0), down(0), up(0)]);
        // 每次按下前都有移动，且至少隔 PRESS_DELAY。
        for (index, (time, cmd)) in sent.iter().enumerate() {
            if *cmd == down(0) {
                let (move_time, previous) = sent[index - 1];
                assert!(matches!(previous, MouseCmd::Move(500, 400)), "{sent:?}");
                assert!(*time - move_time >= 30, "{sent:?}");
            }
        }
        // 第二次点击必须在 Mac 的 0.5s 双击窗口内。
        let presses: Vec<u64> = sent
            .iter()
            .filter(|(_, cmd)| *cmd == down(0))
            .map(|(time, _)| *time)
            .collect();
        assert!(presses[1] - presses[0] < 500, "{presses:?}");
    }

    #[test]
    fn move_after_click_never_overtakes_the_release() {
        // 复现 bug：点 A 后立刻移到 B，松开被推迟，Mac 收到“按住 → 拖到 B → 松开”。
        let base = Instant::now();
        let mut scheduler = MouseScheduler::default();
        scheduler.button(ms(base, 0), 0, true, Some((100, 100)));
        scheduler.button(ms(base, 80), 0, false, Some((100, 100)));
        scheduler.moved(ms(base, 85), Some((700, 500)));
        let sent = drain(&mut scheduler, base, 400);
        let order: Vec<MouseCmd> = sent.iter().map(|(_, cmd)| *cmd).collect();
        assert_eq!(
            order,
            vec![
                MouseCmd::Move(100, 100),
                down(0),
                up(0),
                MouseCmd::Move(700, 500)
            ]
        );
    }

    #[test]
    fn click_a_then_click_b_sends_two_separate_clicks() {
        let base = Instant::now();
        let mut scheduler = MouseScheduler::default();
        scheduler.button(ms(base, 0), 0, true, Some((300, 300)));
        scheduler.button(ms(base, 80), 0, false, Some((300, 300)));
        scheduler.moved(ms(base, 120), Some((700, 500)));
        scheduler.button(ms(base, 130), 0, true, Some((700, 500)));
        scheduler.button(ms(base, 210), 0, false, Some((700, 500)));
        let order: Vec<MouseCmd> = drain(&mut scheduler, base, 600)
            .into_iter()
            .map(|(_, cmd)| cmd)
            .collect();
        // 按下 A 位置、松开，再移到 B、按下、松开：任何时刻都没有“按住时移动”。
        let mut held = false;
        for cmd in &order {
            match cmd {
                MouseCmd::Button { pressed, .. } => held = *pressed,
                MouseCmd::Move(x, y) if held => panic!("按住左键时移动到 {x},{y}：{order:?}"),
                MouseCmd::Move(..) => {}
            }
        }
        assert_eq!(
            order.iter().filter(|cmd| **cmd == down(0)).count(),
            2,
            "{order:?}"
        );
    }

    #[test]
    fn drag_keeps_press_then_moves_then_release() {
        let base = Instant::now();
        let mut scheduler = MouseScheduler::default();
        scheduler.button(ms(base, 0), 0, true, Some((100, 100)));
        scheduler.moved(ms(base, 5), Some((120, 110)));
        scheduler.moved(ms(base, 40), Some((300, 200)));
        scheduler.button(ms(base, 400), 0, false, Some((300, 200)));
        let order: Vec<MouseCmd> = drain(&mut scheduler, base, 600)
            .into_iter()
            .map(|(_, cmd)| cmd)
            .collect();
        assert_eq!(order.first(), Some(&MouseCmd::Move(100, 100)));
        let press = order.iter().position(|cmd| *cmd == down(0)).unwrap();
        let release = order.iter().position(|cmd| *cmd == up(0)).unwrap();
        assert!(press < release);
        // 拖动的移动夹在按下与松开之间，且最终落在终点。
        assert!(order[press + 1..release]
            .iter()
            .all(|cmd| matches!(cmd, MouseCmd::Move(..))));
        assert_eq!(order[release - 1], MouseCmd::Move(300, 200));
    }

    #[test]
    fn consecutive_moves_are_coalesced_while_queued() {
        let base = Instant::now();
        let mut scheduler = MouseScheduler::default();
        // 先让一个按下占住队列（按下前的移动 30ms 后才到点），其后快速移动。
        scheduler.button(ms(base, 0), 0, true, Some((10, 10)));
        for step in 0..50 {
            scheduler.moved(ms(base, 1), Some((20 + step, 20)));
        }
        // 队列：Move、Press、（合并后的）一条 Move。
        assert_eq!(scheduler.queue.len(), 3);
        let order: Vec<MouseCmd> = drain(&mut scheduler, base, 200)
            .into_iter()
            .map(|(_, cmd)| cmd)
            .collect();
        assert_eq!(order.last(), Some(&MouseCmd::Move(69, 20)));
    }

    #[test]
    fn press_outside_the_picture_is_ignored_until_release() {
        let base = Instant::now();
        let mut scheduler = MouseScheduler::default();
        scheduler.button(ms(base, 0), 0, true, None);
        scheduler.button(ms(base, 50), 0, false, Some((5, 5)));
        assert!(drain(&mut scheduler, base, 300).is_empty());
        // 屏蔽已解除：之后的点击正常转发。
        scheduler.button(ms(base, 400), 0, true, Some((5, 5)));
        assert!(!drain(&mut scheduler, base, 600).is_empty());
    }

    #[test]
    fn missed_release_is_recovered_from_the_pointer_level() {
        let base = Instant::now();
        let mut scheduler = MouseScheduler::default();
        scheduler.button(ms(base, 0), 0, true, Some((50, 50)));
        // 没收到松开事件，但 egui 说按键已经抬起。
        scheduler.sync_levels(ms(base, 200), [false, false, false]);
        let order: Vec<MouseCmd> = drain(&mut scheduler, base, 600)
            .into_iter()
            .map(|(_, cmd)| cmd)
            .collect();
        assert_eq!(order, vec![MouseCmd::Move(50, 50), down(0), up(0)]);
    }

    #[test]
    fn levels_do_not_cancel_a_press_that_is_still_down() {
        let base = Instant::now();
        let mut scheduler = MouseScheduler::default();
        scheduler.button(ms(base, 0), 0, true, Some((50, 50)));
        scheduler.sync_levels(ms(base, 10), [true, false, false]);
        let order: Vec<MouseCmd> = drain(&mut scheduler, base, 600)
            .into_iter()
            .map(|(_, cmd)| cmd)
            .collect();
        assert_eq!(order, vec![MouseCmd::Move(50, 50), down(0)]);
    }

    #[test]
    fn clear_drops_pending_commands_and_state() {
        let base = Instant::now();
        let mut scheduler = MouseScheduler::default();
        scheduler.button(ms(base, 0), 0, true, Some((1, 1)));
        scheduler.clear();
        assert!(scheduler.next_due().is_none());
        assert!(drain(&mut scheduler, base, 300).is_empty());
        // 失焦后迟到的“松开”没有对应的按下，应当被忽略。
        scheduler.button(ms(base, 400), 0, false, Some((1, 1)));
        assert!(drain(&mut scheduler, base, 700).is_empty());
    }

    #[test]
    fn right_and_middle_buttons_use_their_own_state() {
        let base = Instant::now();
        let mut scheduler = MouseScheduler::default();
        scheduler.button(ms(base, 0), 1, true, Some((9, 9)));
        scheduler.button(ms(base, 80), 1, false, Some((9, 9)));
        let order: Vec<MouseCmd> = drain(&mut scheduler, base, 300)
            .into_iter()
            .map(|(_, cmd)| cmd)
            .collect();
        assert_eq!(order, vec![MouseCmd::Move(9, 9), down(1), up(1)]);
    }
}
