use super::{Command, KillTimer, Modal, PolicyRequest, SetTimer, TIMER_POLICY, Ui};
use connect_link::{NodePolicy, PolicyResult};
use std::time::{Duration, Instant};

const WAIT_MS: u32 = 8_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Join,
    Relay,
    Rendezvous,
    Reports,
}

impl Setting {
    fn field(self, p: &mut NodePolicy) -> &mut bool {
        match self {
            Self::Join => &mut p.allow_join,
            Self::Relay => &mut p.relay,
            Self::Rendezvous => &mut p.rendezvous,
            Self::Reports => &mut p.reports,
        }
    }

    pub(super) fn value(self, mut p: NodePolicy) -> bool {
        *self.field(&mut p)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Feedback {
    #[default]
    Ready,
    Saved,
    Conflict,
    Unavailable,
    Unconfirmed,
}

/// Never persist this editor as client preferences. It owns one unconfirmed
/// draft and always compares against the last reply from the live node.
#[derive(Default)]
pub(super) struct Editor {
    serial: u64,
    current: Option<NodePolicy>,
    pub draft: Option<NodePolicy>,
    pub pending: Option<PolicyRequest>,
    pub feedback: Feedback,
}

impl Editor {
    pub fn dirty(&self) -> bool {
        self.draft != self.current
    }

    pub fn reset(&mut self) {
        // Don't reuse a ticket after closing and immediately reopening.
        *self = Self {
            serial: self.serial,
            ..Default::default()
        };
    }

    pub fn toggle(&mut self, setting: Setting) {
        if self.pending.is_none()
            && let Some(draft) = &mut self.draft
        {
            let field = setting.field(draft);
            *field = !*field;
            self.feedback = Feedback::Ready;
        }
    }

    pub fn begin(&mut self, save: bool) -> Option<PolicyRequest> {
        if self.pending.is_some() {
            return None;
        }
        let change = if save {
            if !self.dirty() {
                return None;
            }
            Some((self.current?, self.draft?))
        } else {
            self.reset();
            None
        };
        self.serial = self.serial.wrapping_add(1);
        let request = PolicyRequest {
            ticket: self.serial,
            change,
            expires: Instant::now() + Duration::from_millis(WAIT_MS.into()),
        };
        self.pending = Some(request);
        Some(request)
    }

    pub fn complete(&mut self, ticket: u64, reply: Option<(NodePolicy, PolicyResult)>) -> bool {
        let Some(p) = self.pending.filter(|p| p.ticket == ticket) else {
            return false;
        };
        self.reset();
        self.feedback = Feedback::Unconfirmed;
        let Some((current, result)) = reply.filter(|_| Instant::now() < p.expires) else {
            return true;
        };
        self.feedback = match (result, p.change) {
            (PolicyResult::Read, None) => Feedback::Ready,
            (PolicyResult::Applied, Some((_, next))) if current == next => Feedback::Saved,
            (PolicyResult::Conflict, Some(_)) => Feedback::Conflict,
            (PolicyResult::Unavailable, _) => Feedback::Unavailable,
            _ => return true,
        };
        self.current = Some(current);
        self.draft = Some(current);
        true
    }
}

impl Ui {
    pub(super) fn request_policy(&mut self, save: bool) {
        if !self.view.admin() || self.view.modal != Some(Modal::NodeSettings) {
            return;
        }
        let Some(p) = self.view.policy.begin(save) else {
            return;
        };
        self.main.targets.clear();
        if unsafe { SetTimer(self.windows.main, TIMER_POLICY, WAIT_MS, None) } == 0
            || !self.send(Command::Policy(p))
        {
            self.receive_policy(p.ticket, None);
        }
    }

    pub(super) fn receive_policy(
        &mut self,
        ticket: u64,
        reply: Option<(NodePolicy, PolicyResult)>,
    ) {
        if self.view.admin()
            && self.view.modal == Some(Modal::NodeSettings)
            && self.view.policy.complete(ticket, reply)
        {
            unsafe {
                KillTimer(self.windows.main, TIMER_POLICY);
            }
            self.main.targets.clear();
        }
    }

    pub(super) fn policy_timeout(&mut self) {
        if let Some(p) = self.view.policy.pending {
            // A stale WM_TIMER can outlive KillTimer and a new request.
            if let Some(left) = p.expires.checked_duration_since(Instant::now()) {
                let wait = (left.as_millis() as u32).max(10);
                if unsafe { SetTimer(self.windows.main, TIMER_POLICY, wait, None) } != 0 {
                    return;
                }
            }
            self.receive_policy(p.ticket, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: NodePolicy = NodePolicy {
        allow_join: false,
        relay: true,
        rendezvous: true,
        reports: false,
    };

    #[test]
    fn node_policy_changes_only_save_against_the_confirmed_version() {
        let mut e = Editor::default();
        assert!(e.begin(true).is_none());
        let read = e.begin(false).unwrap();
        e.toggle(Setting::Relay);
        assert_eq!(e.draft, None);
        assert!(e.complete(read.ticket, Some((BASE, PolicyResult::Read))));
        assert!(e.begin(true).is_none());
        for key in [
            Setting::Join,
            Setting::Relay,
            Setting::Rendezvous,
            Setting::Reports,
        ] {
            e.toggle(key);
            let save = e.begin(true).unwrap();
            let (expected, next) = save.change.unwrap();
            assert_eq!(Some(expected), e.current);
            assert_ne!(key.value(expected), key.value(next));
            assert_ne!(e.feedback, Feedback::Saved);
            e.toggle(key);
            assert_eq!(e.draft, Some(next));
            assert!(e.begin(false).is_none() && e.begin(true).is_none());
            assert!(e.complete(save.ticket, Some((next, PolicyResult::Applied))));
            assert_eq!(e.feedback, Feedback::Saved);
            assert!(!e.dirty());
        }
    }

    #[test]
    fn node_policy_conflicts_and_timeouts_require_a_fresh_confirmation() {
        let mut e = Editor::default();
        let first = e.begin(false).unwrap();
        e.reset();
        let second = e.begin(false).unwrap();
        assert!(!e.complete(first.ticket, Some((BASE, PolicyResult::Read))));
        assert!(e.complete(second.ticket, Some((BASE, PolicyResult::Read))));
        e.toggle(Setting::Join);
        let conflict = e.begin(true).unwrap();
        let external = NodePolicy {
            relay: false,
            ..BASE
        };
        assert!(e.complete(conflict.ticket, Some((external, PolicyResult::Conflict))));
        assert_eq!(e.draft, Some(external));
        assert_eq!(e.feedback, Feedback::Conflict);
        assert!(e.begin(true).is_none());
        e.toggle(Setting::Reports);
        let save = e.begin(true).unwrap();
        assert!(e.complete(save.ticket, Some((external, PolicyResult::Unavailable))));
        assert_eq!(e.feedback, Feedback::Unavailable);
        assert_eq!(e.draft, Some(external));
        e.toggle(Setting::Reports);
        let retry = e.begin(true).unwrap();
        e.pending.as_mut().unwrap().expires = Instant::now();
        assert!(e.complete(
            retry.ticket,
            Some((retry.change.unwrap().1, PolicyResult::Applied))
        ));
        assert_eq!(e.feedback, Feedback::Unconfirmed);
        assert!(e.draft.is_none() && e.begin(true).is_none());
        let read = e.begin(false).unwrap();
        assert!(e.complete(read.ticket, None));
        assert!(e.draft.is_none());
    }

    #[test]
    #[ignore = "Requires scripts/isolated-tests.py. Hidden windows and a disposable loopback node."]
    fn live_node_policy() -> anyhow::Result<()> {
        use crate::ui::{
            Background, Event, Library, Prefs, Status, Tap, Wins, procedure, register,
        };
        use anyhow::{Result, ensure};

        fn connect(key: iroh::SecretKey) -> Result<Ui> {
            let mut u = Ui::new(Wins::new()?, Prefs::default(), key.public());
            u.view.first = false;
            u.view.path = None;
            u.view.prefs.name = "QA".into();
            u.view.prefs.system_network = true;
            u.view.prefs.auto_lan = false;
            u.animations = false;
            u.engine = Some(Background::open(key, u.events.clone())?);
            ensure!(u.send(Command::GoOnline(u.view.prefs.clone())));
            Ok(u)
        }
        fn wait(u: &mut Ui, until: impl Fn(&Ui) -> bool) -> Result<()> {
            let end = Instant::now() + Duration::from_secs(10);
            while !until(u) {
                let event =
                    u.rx.recv_timeout(end.saturating_duration_since(Instant::now()))?;
                u.event(event);
            }
            Ok(())
        }

        let key = crate::net::isolated::require()?;
        let _graphics = Library::init()?;
        register(Some(procedure))?;
        let mut u = connect(key)?;
        wait(&mut u, |u| u.view.admin())?;
        u.tap(Tap::NodeSettings);
        u.tap(Tap::Cancel);
        u.tap(Tap::NodeSettings);
        wait(&mut u, |u| u.view.policy.pending.is_none())?;
        let original = u
            .view
            .policy
            .current
            .ok_or_else(|| anyhow::anyhow!("missing policy"))?;
        ensure!(u.view.roster.accept_reports == original.reports);
        let changed = NodePolicy {
            reports: !original.reports,
            ..original
        };
        u.tap(Tap::PolicyToggle(Setting::Reports));
        u.tap(Tap::PolicySave);
        ensure!(u.view.policy.pending.is_some());
        wait(&mut u, |u| {
            u.view.policy.pending.is_none() && u.view.roster.accept_reports == changed.reports
        })?;
        ensure!(
            u.view.policy.feedback == Feedback::Saved && u.view.policy.current == Some(changed)
        );

        // A second editor saved the change while this one still displayed the old policy.
        u.view.policy.current = Some(original);
        u.tap(Tap::PolicySave);
        wait(&mut u, |u| u.view.policy.pending.is_none())?;
        ensure!(u.view.policy.feedback == Feedback::Conflict && !u.view.policy.dirty());
        ensure!(u.view.policy.current == Some(changed));
        u.tap(Tap::PolicyToggle(Setting::Reports));
        u.tap(Tap::PolicySave);
        wait(&mut u, |u| {
            u.view.policy.pending.is_none() && u.view.roster.accept_reports == original.reports
        })?;
        ensure!(
            u.view.policy.feedback == Feedback::Saved && u.view.policy.current == Some(original)
        );

        ensure!(u.send(Command::Retry));
        wait(&mut u, |u| u.view.status == Status::Offline)?;
        ensure!(u.view.modal.is_none() && u.view.policy.current.is_none());
        u.tap(Tap::NodeSettings);
        ensure!(u.view.modal.is_none());
        wait(&mut u, |u| u.view.admin())?;
        u.tap(Tap::NodeSettings);
        wait(&mut u, |u| u.view.policy.pending.is_none())?;
        ensure!(u.view.policy.current == Some(original));
        if original.allow_join {
            let mut guest = connect(iroh::SecretKey::generate())?;
            wait(&mut guest, |g| g.view.status == Status::Waiting)?;
            guest.tap(Tap::NodeSettings);
            ensure!(guest.view.modal.is_none());
            ensure!(guest.send(Command::Policy(PolicyRequest {
                ticket: 451,
                expires: Instant::now() + Duration::from_secs(2),
                change: None,
            })));
            let end = Instant::now() + Duration::from_secs(4);
            loop {
                match guest
                    .rx
                    .recv_timeout(end.saturating_duration_since(Instant::now()))?
                {
                    Event::Policy(451, None) => break,
                    Event::Policy(..) => anyhow::bail!("unexpected policy response to guest"),
                    e => guest.event(e),
                }
            }
        }
        Ok(())
    }
}
