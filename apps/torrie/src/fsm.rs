//! One torrent's state machine for changes Torrie makes to it. Pausing, resuming, refreshing peers, re-checking,
//! moving and removing each take a moment on the runtime, and two at once can undo each other (a re-check reading
//! a refresh's moment paused as the user's pause, a removal finding nothing mid re-check). So every change goes
//! through a [`Slot`]: one runs at a time, the rest wait their turn or are dropped by the rules in
//! [`Slot::submit`].

use std::{collections::VecDeque, path::PathBuf};

/// Who asked: the user (window, remotes, plugins) or Torrie itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    User,
    Retry,
    Queue,
    Ratio,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cmd {
    Pause(Source),
    Resume(Source),
    /// Pause and resume for fresh peers.
    Kick,
    /// Re-check the data in place (`None`), or move it to a folder first (`Some((dir, move_files))`).
    Reload(Option<(PathBuf, bool)>),
    Files(Option<(usize, bool)>),
    Remove {
        delete_files: bool,
    },
}

/// What a running command is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Toggle,
    Kick,
    Reload,
    Files,
    Remove,
}

impl Cmd {
    pub fn op(&self) -> Op {
        match self {
            Cmd::Pause(_) | Cmd::Resume(_) => Op::Toggle,
            Cmd::Kick => Op::Kick,
            Cmd::Reload(_) => Op::Reload,
            Cmd::Files(_) => Op::Files,
            Cmd::Remove { .. } => Op::Remove,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Busy(Op),
    /// Removed; anything more for it is dropped.
    Gone,
}

#[derive(Debug, Default)]
pub struct Slot {
    pub phase: Phase,
    /// Commands waiting for the running one, first in line first.
    pub waiting: VecDeque<Cmd>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Run it now; the slot is now `Busy(cmd.op())`.
    Run,
    /// It runs when what's ahead of it finishes (see [`Slot::finish`]).
    Wait,
    /// Pointless or overtaken; forget it.
    Drop,
}

impl Slot {
    /// Queues `cmd` by the rules for what may overlap what.
    pub fn submit(&mut self, cmd: Cmd) -> Decision {
        match self.phase {
            Phase::Gone => return Decision::Drop,
            Phase::Idle => {
                self.phase = Phase::Busy(cmd.op());
                return Decision::Run;
            }
            Phase::Busy(_) => {}
        }
        if self.phase == Phase::Busy(Op::Remove) {
            return Decision::Drop;
        }
        if self.waiting.iter().any(|c| matches!(c, Cmd::Remove { .. })) {
            return Decision::Drop;
        }
        match cmd {
            Cmd::Kick => Decision::Drop,
            Cmd::Remove { .. } => {
                self.waiting.clear();
                self.waiting.push_back(cmd);
                Decision::Wait
            }
            // Torrie's own wishes are re-decided next pass; they must never queue behind the user.
            Cmd::Pause(s) | Cmd::Resume(s) if s != Source::User => Decision::Drop,
            Cmd::Pause(_) | Cmd::Resume(_) => {
                self.waiting
                    .retain(|c| !matches!(c, Cmd::Pause(_) | Cmd::Resume(_)));
                self.waiting.push_back(cmd);
                Decision::Wait
            }
            Cmd::Files(_) | Cmd::Reload(Some(_)) => {
                self.waiting.push_back(cmd);
                Decision::Wait
            }
            Cmd::Reload(None) => {
                let reloading = self.phase == Phase::Busy(Op::Reload)
                    || self.waiting.iter().any(|c| matches!(c, Cmd::Reload(_)));
                if reloading {
                    Decision::Drop
                } else {
                    self.waiting.push_back(cmd);
                    Decision::Wait
                }
            }
        }
    }

    /// The running command ended; `removed` when it was a removal that succeeded. Returns the next waiting command,
    /// which the caller runs now (the slot is `Busy` with its op), or `None` (the slot is `Idle`, or `Gone`).
    pub fn finish(&mut self, removed: bool) -> Option<Cmd> {
        if matches!(self.phase, Phase::Idle | Phase::Gone) {
            debug_assert!(false, "finish on an idle or gone slot");
            return None;
        }
        if removed {
            self.phase = Phase::Gone;
            self.waiting.clear();
            return None;
        }
        match self.waiting.pop_front() {
            Some(cmd) => {
                self.phase = Phase::Busy(cmd.op());
                Some(cmd)
            }
            None => {
                self.phase = Phase::Idle;
                None
            }
        }
    }

    /// Mid peer refresh: briefly paused, but running as far as anyone should see.
    pub fn kicking(&self) -> bool {
        self.phase == Phase::Busy(Op::Kick)
    }

    /// Nothing running or waiting: the slot can be dropped from its map. (A gone slot can be too; its torrent is
    /// out of the session, so a late command just finds nothing.)
    pub fn idle(&self) -> bool {
        self.phase == Phase::Idle && self.waiting.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pause(s: Source) -> Cmd {
        Cmd::Pause(s)
    }

    fn resume(s: Source) -> Cmd {
        Cmd::Resume(s)
    }

    #[test]
    fn submit_rules() {
        let reload = Cmd::Reload(None);
        let remove = Cmd::Remove {
            delete_files: false,
        };
        // (phase, waiting, cmd, decision, phase after, waiting after)
        type Case = (Phase, Vec<Cmd>, Cmd, Decision, Phase, Vec<Cmd>);
        let cases: Vec<Case> = vec![
            // 1: gone drops everything.
            (
                Phase::Gone,
                vec![],
                Cmd::Kick,
                Decision::Drop,
                Phase::Gone,
                vec![],
            ),
            // 2: idle runs at once.
            (
                Phase::Idle,
                vec![],
                pause(Source::User),
                Decision::Run,
                Phase::Busy(Op::Toggle),
                vec![],
            ),
            // 3: a removal in flight drops everything.
            (
                Phase::Busy(Op::Remove),
                vec![],
                Cmd::Reload(None),
                Decision::Drop,
                Phase::Busy(Op::Remove),
                vec![],
            ),
            // 4: a queued removal drops everything behind it.
            (
                Phase::Busy(Op::Toggle),
                vec![remove.clone()],
                Cmd::Reload(None),
                Decision::Drop,
                Phase::Busy(Op::Toggle),
                vec![remove.clone()],
            ),
            // 5: never queue a kick.
            (
                Phase::Busy(Op::Toggle),
                vec![],
                Cmd::Kick,
                Decision::Drop,
                Phase::Busy(Op::Toggle),
                vec![],
            ),
            // 6: a removal clears the queue ahead of it.
            (
                Phase::Busy(Op::Toggle),
                vec![reload.clone()],
                remove.clone(),
                Decision::Wait,
                Phase::Busy(Op::Toggle),
                vec![remove.clone()],
            ),
            // 7: Torrie's own wishes never queue.
            (
                Phase::Busy(Op::Toggle),
                vec![],
                pause(Source::Retry),
                Decision::Drop,
                Phase::Busy(Op::Toggle),
                vec![],
            ),
            // 8: the latest user wish wins and goes last.
            (
                Phase::Busy(Op::Toggle),
                vec![pause(Source::User), reload.clone()],
                resume(Source::User),
                Decision::Wait,
                Phase::Busy(Op::Toggle),
                vec![reload.clone(), resume(Source::User)],
            ),
            // 9a: a reload while reloading is pointless.
            (
                Phase::Busy(Op::Reload),
                vec![],
                Cmd::Reload(None),
                Decision::Drop,
                Phase::Busy(Op::Reload),
                vec![],
            ),
            // 9b: a second reload is pointless.
            (
                Phase::Busy(Op::Toggle),
                vec![reload.clone()],
                Cmd::Reload(None),
                Decision::Drop,
                Phase::Busy(Op::Toggle),
                vec![reload.clone()],
            ),
            // 9c: otherwise a reload waits.
            (
                Phase::Busy(Op::Toggle),
                vec![],
                reload.clone(),
                Decision::Wait,
                Phase::Busy(Op::Toggle),
                vec![reload.clone()],
            ),
        ];
        for (phase, waiting, cmd, decision, want_phase, want_waiting) in cases {
            let mut slot = Slot {
                phase,
                waiting: waiting.iter().cloned().collect(),
            };
            let ctx = format!("{phase:?} {waiting:?} {cmd:?}");
            assert_eq!(slot.submit(cmd.clone()), decision, "{ctx}");
            assert_eq!(slot.phase, want_phase, "{ctx}");
            let want: VecDeque<Cmd> = want_waiting.iter().cloned().collect();
            assert_eq!(slot.waiting, want, "{ctx}");
        }
    }

    #[test]
    fn finish_chains_the_queue() {
        let mut slot = Slot::default();
        assert_eq!(slot.submit(Cmd::Kick), Decision::Run);
        assert!(slot.kicking());
        assert_eq!(slot.submit(pause(Source::User)), Decision::Wait);

        let next = slot.finish(false).expect("the queued pause");
        assert_eq!(next, pause(Source::User));
        assert_eq!(slot.phase, Phase::Busy(Op::Toggle));
        assert!(!slot.kicking());
        assert!(!slot.idle());

        assert_eq!(slot.finish(false), None);
        assert_eq!(slot.phase, Phase::Idle);
        assert!(slot.idle());
    }

    #[test]
    fn removal_wins_and_ends_the_slot() {
        let mut slot = Slot::default();
        assert_eq!(slot.submit(Cmd::Reload(None)), Decision::Run);
        assert_eq!(
            slot.submit(Cmd::Remove { delete_files: true }),
            Decision::Wait
        );
        // A user wish behind the queued removal is overtaken by it.
        assert_eq!(slot.submit(resume(Source::User)), Decision::Drop);
        assert_eq!(
            slot.waiting,
            VecDeque::from([Cmd::Remove { delete_files: true }])
        );

        let next = slot.finish(false).expect("the queued removal");
        assert_eq!(next, Cmd::Remove { delete_files: true });
        assert_eq!(slot.phase, Phase::Busy(Op::Remove));

        assert_eq!(slot.finish(true), None);
        assert_eq!(slot.phase, Phase::Gone);
        assert!(slot.waiting.is_empty());
        assert_eq!(slot.submit(Cmd::Kick), Decision::Drop);
        assert!(!slot.idle());
    }

    #[test]
    fn the_latest_user_wish_wins() {
        let mut slot = Slot::default();
        assert_eq!(slot.submit(pause(Source::User)), Decision::Run);
        assert_eq!(slot.submit(pause(Source::User)), Decision::Wait);
        assert_eq!(slot.submit(resume(Source::User)), Decision::Wait);
        assert_eq!(slot.waiting, VecDeque::from([resume(Source::User)]));
        assert_eq!(slot.finish(false), Some(resume(Source::User)));
    }

    #[test]
    fn kicking_only_while_refreshing() {
        for phase in [
            Phase::Idle,
            Phase::Busy(Op::Toggle),
            Phase::Busy(Op::Reload),
            Phase::Busy(Op::Remove),
            Phase::Gone,
        ] {
            let slot = Slot {
                phase,
                waiting: VecDeque::new(),
            };
            assert!(!slot.kicking(), "{phase:?}");
        }
        let slot = Slot {
            phase: Phase::Busy(Op::Kick),
            waiting: VecDeque::new(),
        };
        assert!(slot.kicking());
    }

    #[test]
    fn moves_and_file_edits_stay_ordered() {
        let mut slot = Slot::default();
        let commands = [
            Cmd::Files(Some((1, false))),
            Cmd::Files(None),
            Cmd::Reload(Some(("/new".into(), true))),
        ];
        assert_eq!(slot.submit(Cmd::Reload(None)), Decision::Run);
        for cmd in &commands {
            assert_eq!(slot.submit(cmd.clone()), Decision::Wait);
        }
        for cmd in commands {
            assert_eq!(slot.finish(false), Some(cmd));
        }
        assert_eq!(slot.finish(false), None);
    }
}
