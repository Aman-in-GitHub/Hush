use std::future;

use anyhow::Result;
use futures::{
    StreamExt as _,
    stream::{self, BoxStream},
};
use zbus::{
    Connection, MatchRule, MessageStream, message, proxy,
    zvariant::{OwnedFd, OwnedObjectPath},
};

#[proxy(
    interface = "org.freedesktop.login1.Manager",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1",
    gen_blocking = false
)]
trait Manager {
    fn get_session(&self, id: &str) -> zbus::Result<OwnedObjectPath>;

    fn inhibit(&self, what: &str, who: &str, why: &str, mode: &str) -> zbus::Result<OwnedFd>;

    #[zbus(signal)]
    fn prepare_for_sleep(&self, is_starting: bool) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.login1.Session",
    default_service = "org.freedesktop.login1",
    default_path = "/org/freedesktop/login1/session/auto",
    gen_blocking = false
)]
trait Session {
    #[zbus(property)]
    fn id(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn locked_hint(&self) -> zbus::Result<bool>;

    #[zbus(signal)]
    fn lock(&self) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.freedesktop.ScreenSaver",
    default_service = "org.freedesktop.ScreenSaver",
    default_path = "/org/freedesktop/ScreenSaver",
    gen_blocking = false
)]
trait ScreenSaver {
    fn inhibit(&self, application: &str, reason: &str) -> zbus::Result<u32>;
}

enum Event {
    Lock,
    Sleep,
    Wake,
}

pub async fn watch(mut lock: impl FnMut()) -> Result<()> {
    let mut manager = None;
    let mut events = stream::SelectAll::new();
    if let Ok(system) = Connection::system().await {
        let proxy = ManagerProxy::new(&system).await?;
        events.push(sleep_events(&proxy).await?);
        manager = Some(proxy);
        if let Ok(locks) = session_events(&system).await {
            events.extend(locks);
        }
    }
    if let Ok(session) = Connection::session().await {
        events.push(screen_events(&session).await?);
    }

    let mut sleep_delay = delay_sleep(manager.as_ref()).await;
    while let Some(event) = events.next().await {
        match event {
            Event::Lock => lock(),
            Event::Sleep => {
                lock();
                drop(sleep_delay.take());
            }
            Event::Wake => sleep_delay = delay_sleep(manager.as_ref()).await,
        }
    }
    Ok(())
}

pub async fn keep_awake() -> Result<()> {
    let connection = Connection::session().await?;
    ScreenSaverProxy::new(&connection)
        .await?
        .inhibit("Hush", "Playing a video")
        .await?;
    future::pending().await
}

async fn delay_sleep(manager: Option<&ManagerProxy<'_>>) -> Option<OwnedFd> {
    manager?
        .inhibit("sleep", "Hush", "Locking the vault", "delay")
        .await
        .ok()
}

async fn sleep_events(manager: &ManagerProxy<'_>) -> Result<BoxStream<'static, Event>> {
    let signals = manager.receive_prepare_for_sleep().await?;
    Ok(signals
        .map(|signal| match signal.args() {
            Ok(args) if !args.is_starting => Event::Wake,
            _ => Event::Sleep,
        })
        .boxed())
}

async fn session_events(system: &Connection) -> Result<[BoxStream<'static, Event>; 2]> {
    let id = SessionProxy::new(system).await?.id().await?;
    let path = ManagerProxy::new(system).await?.get_session(&id).await?;
    let session = SessionProxy::builder(system).path(path)?.build().await?;
    let locks = session.receive_lock().await?.map(|_| Event::Lock);
    let hints = session
        .receive_locked_hint_changed()
        .await
        .filter_map(async |change| change.get().await.ok()?.then_some(Event::Lock));
    Ok([locks.boxed(), hints.boxed()])
}

async fn screen_events(session: &Connection) -> Result<BoxStream<'static, Event>> {
    let rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .member("ActiveChanged")?
        .build();
    let signals = MessageStream::for_match_rule(rule, session, None).await?;
    Ok(signals
        .filter_map(async |signal| {
            let is_active = signal.ok()?.body().deserialize::<bool>().ok()?;
            is_active.then_some(Event::Lock)
        })
        .boxed())
}
