//! One-shot interruption AFTER the real owned-creation intent save, BEFORE rename.
//! This observer never constructs, repairs, or writes creation evidence.
use crate::dirs::QumaDirs;
use std::{
    path::PathBuf,
    sync::{mpsc, Mutex},
    time::Duration,
};

pub(crate) const INTERRUPTION: &str = "test interruption after durable creation intent";

struct Probe {
    root: PathBuf,
    client: u32,
    entered: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
    resumed: mpsc::Sender<bool>,
}
static PROBE: Mutex<Option<Probe>> = Mutex::new(None);

pub(crate) fn arm(
    dirs: &QumaDirs,
    client: u32,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>, mpsc::Receiver<bool>) {
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel();
    let (resumed_tx, resumed) = mpsc::channel();
    assert!(
        PROBE
            .lock()
            .unwrap()
            .replace(Probe {
                root: dirs.root.clone(),
                client,
                entered: entered_tx,
                release: release_rx,
                resumed: resumed_tx,
            })
            .is_none(),
        "creation intent probe already armed"
    );
    (entered, release, resumed)
}

pub(crate) fn after_save(dirs: &QumaDirs, client: u32) -> anyhow::Result<()> {
    let probe = {
        let mut slot = PROBE.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|p| p.root == dirs.root && p.client == client)
        {
            slot.take()
        } else {
            None
        }
    };
    if let Some(probe) = probe {
        probe
            .entered
            .send(())
            .map_err(|_| anyhow::anyhow!("creation intent observer gone"))?;
        let released = probe.release.recv_timeout(Duration::from_secs(10));
        let _ = probe.resumed.send(released.is_ok());
        released?;
        anyhow::bail!(INTERRUPTION);
    }
    Ok(())
}
