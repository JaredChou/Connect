//! Owner-only consent for an official release. The presence protocol never
//! accepts an executable, URL, path, shell text, or a client-supplied manifest.
use crate::registry::Presence;
use anyhow::Result;
use connect_link::{Notice, SignedUpdate};
use std::{path::PathBuf, sync::Arc, time::Instant};
use tokio::sync::watch;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::manage;

#[cfg(any(target_os = "linux", test))]
const OFFER_LIFETIME: std::time::Duration = std::time::Duration::from_secs(12 * 3600);

#[derive(Default)]
struct State {
    prepared: Option<(SignedUpdate, Instant)>,
    applying: bool,
}

impl State {
    fn available(&self) -> Option<&SignedUpdate> {
        self.prepared
            .as_ref()
            .filter(|(_, until)| !self.applying && Instant::now() < *until)
            .map(|(offer, _)| offer)
    }

    // Comparing and claiming take place under the same write lock. Losing
    // ownership of the login also prevents reusing the previous session's UI.
    fn claim(&mut self, shown: &SignedUpdate) -> bool {
        if self.available() != Some(shown) {
            return false;
        }
        self.applying = true;
        true
    }
}

pub struct Manager {
    script: Option<PathBuf>,
    state: watch::Sender<State>,
}

impl Manager {
    pub fn start(eligible: bool) -> Arc<Self> {
        #[cfg(target_os = "linux")]
        let script = eligible.then(linux::managed_installation).flatten();
        #[cfg(not(target_os = "linux"))]
        let script = {
            let _ = eligible;
            None
        };
        let this = Arc::new(Self {
            script,
            state: watch::channel(State::default()).0,
        });
        #[cfg(target_os = "linux")]
        if let Some(script) = &this.script {
            tokio::spawn(linux::poll(script.clone(), this.state.clone()));
        }
        this
    }

    pub fn enabled(&self) -> bool {
        self.script.is_some()
    }

    pub fn session(&self) -> Session {
        Session {
            rx: self.state.subscribe(),
            watching: false,
            shown: None,
        }
    }

    fn claim(&self, p: &Presence, shown: &SignedUpdate) -> Result<bool> {
        p.administrator(|| Ok(self.state.send_if_modified(|s| s.claim(shown))))
    }
}

pub struct Session {
    rx: watch::Receiver<State>,
    watching: bool,
    shown: Option<SignedUpdate>,
}

impl Session {
    pub async fn changed(&mut self) -> Result<()> {
        if !self.watching {
            std::future::pending::<()>().await;
        }
        self.rx.changed().await?;
        Ok(())
    }

    pub fn announcement(&mut self, p: &Presence) -> Result<Notice> {
        p.administrator(|| {
            self.watching = true;
            self.shown = self.rx.borrow_and_update().available().cloned();
            Ok(Notice::NodeUpgrade {
                offer: self.shown.clone(),
            })
        })
    }

    pub fn approve(
        &mut self,
        p: &Presence,
        manager: &Manager,
        build: u64,
        sha256: &str,
    ) -> Result<bool> {
        let Some(offer) = self
            .shown
            .take_if(|m| self.watching && m.update.build == build && m.update.sha256 == sha256)
        else {
            return Ok(false);
        };
        if !manager.enabled() || !manager.claim(p, &offer)? {
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        if let Some(script) = &manager.script
            && linux::apply(script, &offer, manager.state.clone()).is_ok()
        {
            return Ok(true);
        }
        manager.state.send_modify(|s| s.applying = false);
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Registry;
    use connect_link::{Device, Update};
    use iroh_base::SecretKey;

    #[test]
    fn only_current_owner_may_approve_the_exact_offer_once() {
        let tmp = tempfile::tempdir().unwrap();
        let device = || Device {
            id: SecretKey::generate().public(),
            name: "Test".into(),
            computer: "PC".into(),
        };
        let owner = device();
        let registry =
            Registry::open(Some(owner.id), tmp.path().join("members"), true, true).unwrap();
        let old = registry.register(owner.clone()).unwrap();
        let guest = registry.register(device()).unwrap();
        registry.update_member(&old, guest.id, true).unwrap();
        let active = registry.register(owner).unwrap();
        let mgr = Manager::start(false);
        let image = |n| {
            Update::for_binary(n, "0.1.1".into(), b"sample")
                .sign(&SecretKey::generate())
                .unwrap()
        };
        let offer = image(2);
        mgr.state
            .send_modify(|s| s.prepared = Some((offer.clone(), Instant::now() + OFFER_LIFETIME)));
        let mut feed = mgr.session();
        for p in [&old, &guest] {
            assert!(feed.announcement(p).is_err());
            assert!(mgr.claim(p, &offer).is_err());
        }
        let digest = &offer.update.sha256;
        assert!(!feed.approve(&active, &mgr, 2, digest).unwrap());
        assert!(matches!(feed.announcement(&active).unwrap(),
            Notice::NodeUpgrade { offer: Some(m) } if m == offer));
        assert!(!feed.approve(&active, &mgr, 3, digest).unwrap());
        assert!(!feed.approve(&active, &mgr, 2, "wrong").unwrap());
        assert!(!mgr.claim(&active, &image(3)).unwrap());
        assert!(mgr.claim(&active, &offer).unwrap());
        assert!(!mgr.claim(&active, &offer).unwrap());
        assert!(matches!(
            feed.announcement(&active).unwrap(),
            Notice::NodeUpgrade { offer: None }
        ));
        mgr.state.send_modify(|s| {
            s.applying = false;
            s.prepared = Some((offer.clone(), Instant::now()));
        });
        assert!(!mgr.claim(&active, &offer).unwrap());
    }
}
