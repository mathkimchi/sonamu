//! logind (#180, tty only): locks on its session's `Lock` signal (`loginctl lock-session`) and before sleep,
//! holding sleep back (a delay inhibitor) until the screens are locked

use futures_lite::StreamExt as _;
use std::{sync::mpsc, time::Duration};
use zbus::{Connection, OwnedObjectPath, Proxy};

/// Within logind's default `InhibitDelayMaxSec` (5 s)
const LOCK_TIMEOUT: Duration = Duration::from_secs(4);

/// Watches logind on a thread: `lock` asks the runner to lock; it answers on the returned sender once locked
pub fn watch(lock: calloop::channel::Sender<()>) -> mpsc::Sender<()> {
    let (locked_sender, locked) = mpsc::channel();
    std::thread::spawn(move || {
        if let Err(err) = zbus::block_on(run(&lock, &locked)) {
            eprintln!("Not locking on logind's signals: {err}");
        }
    });
    locked_sender
}

enum Signal {
    Lock,
    /// `PrepareForSleep`: true before sleeping, false after waking
    Sleep(bool),
}

async fn run(lock: &calloop::channel::Sender<()>, locked: &mpsc::Receiver<()>) -> zbus::Result<()> {
    let connection = Connection::system().await?;
    let manager = Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    // as a user service, Sonamu isn't in the session's scope, so by its id (imported by `sonamu-session`)
    let session: OwnedObjectPath = match std::env::var("XDG_SESSION_ID") {
        Ok(id) => manager.call("GetSession", &(id,)).await?,
        Err(_) => {
            manager
                .call("GetSessionByPID", &(std::process::id(),))
                .await?
        }
    };
    let session = Proxy::new(
        &connection,
        "org.freedesktop.login1",
        session,
        "org.freedesktop.login1.Session",
    )
    .await?;

    let mut signals = session
        .receive_signal("Lock")
        .await?
        .map(|_| Signal::Lock)
        .or(manager
            .receive_signal("PrepareForSleep")
            .await?
            .map(|message| Signal::Sleep(message.body().deserialize().unwrap_or(false))));

    let mut inhibitor = inhibit(&manager).await;
    while let Some(signal) = signals.next().await {
        match signal {
            Signal::Lock => {
                let _ = lock.send(());
            }
            Signal::Sleep(true) => {
                // answers to earlier locks
                while locked.try_recv().is_ok() {}
                let _ = lock.send(());
                if locked.recv_timeout(LOCK_TIMEOUT).is_err() {
                    eprintln!("Sleeping before the screens locked");
                }
                inhibitor = None;
            }
            Signal::Sleep(false) => {
                if inhibitor.is_none() {
                    inhibitor = inhibit(&manager).await;
                }
            }
        }
    }
    drop(inhibitor);
    Ok(())
}

/// Delays sleep until the fd is dropped
async fn inhibit(manager: &Proxy<'_>) -> Option<zbus::OwnedFd> {
    manager
        .call(
            "Inhibit",
            &(
                "sleep",
                "Sonamu",
                "Lock the screens before sleeping",
                "delay",
            ),
        )
        .await
        .inspect_err(|err| eprintln!("Couldn't delay sleep to lock first: {err}"))
        .ok()
}
