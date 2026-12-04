#![cfg(not(target_os = "macos"))]
//! Linux only: the session bus, the tray and the desktop integration.

//! The tray's D-Bus watcher against a real daemon object on a private bus.

mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use token_station::backend::{Backend, SetSettingsError};
use token_station::dbus::{BUS_NAME, service};
use token_station::publish::Publisher;
use token_station::tray::client::{self, Update};
use ts_core::assemble::assemble;
use ts_core::config::Config;
use ts_core::{Level, ProviderId, ProviderSnapshot, ProviderState, Snapshot};
use zbus::fdo::{RequestNameFlags, RequestNameReply};

/// A backend that only counts refreshes.
#[derive(Default)]
struct CountingBackend {
    refreshes: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl Backend for CountingBackend {
    async fn refresh(&self) {
        self.refreshes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    async fn history(&self, _: ProviderId, _: &str, _: i64) -> Vec<(i64, f64)> {
        Vec::new()
    }

    fn settings_json(&self) -> String {
        Config::default().to_json()
    }

    async fn set_settings(&self, _: &str) -> Result<(), SetSettingsError> {
        Ok(())
    }

    async fn ingest_claude_statusline(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Build a snapshot at the given revision and usage without a live reset countdown.
fn snapshot(revision: u64, percent: f64) -> Snapshot {
    let mut claude = ProviderSnapshot::empty(ProviderId::Claude, ProviderState::Ok);
    claude.windows = vec![ts_core::UsageWindow {
        id: "session".into(),
        label: "Session".into(),
        kind: ts_core::WindowKind::Session,
        used_percent: percent,
        resets_at: None,
        window_minutes: Some(300),
        level: Level::Normal,
        source: "oauth".into(),
        observed_at: 1_790_596_740,
    }];
    assemble(revision, 1_790_596_800, &[claude], &Config::default())
}

/// Publish the initial snapshot at the daemon's bus name on the private bus.
///
/// # Panics
/// The private bus must accept the daemon object and name.
async fn serve(bus: &common::PrivateBus, initial: Snapshot) -> (zbus::Connection, Arc<Publisher>) {
    let connection = bus.connect().await;
    let publisher = Publisher::new(initial);
    service::serve(
        &connection,
        Arc::clone(&publisher),
        Arc::new(CountingBackend::default()),
    )
    .await
    .expect("object served");
    publisher.attach(std::sync::Arc::new(
        token_station::dbus::sink::PropertiesSink::new(connection.clone()),
    ));
    let reply = connection
        .request_name_with_flags(BUS_NAME, RequestNameFlags::DO_NOT_QUEUE)
        .await
        .expect("name request answered");
    assert_eq!(reply, RequestNameReply::PrimaryOwner);
    (connection, publisher)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_tray_reads_the_running_daemon() {
    let bus = private_bus_or_skip!();
    let (_daemon, _publisher) = serve(&bus, snapshot(1, 34.0)).await;

    let connection = bus.connect().await;
    let first = client::initial_snapshot(&connection)
        .await
        .expect("a snapshot");
    assert_eq!(first.revision, 1);
    assert_eq!(first.meter.bars[0].percent, Some(34.0));
    // And it can ask for a refresh.
    client::request_refresh(&connection).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_snapshot_reaches_the_tray() {
    let bus = private_bus_or_skip!();
    let (_daemon, publisher) = serve(&bus, snapshot(1, 34.0)).await;

    let connection = bus.connect().await;
    let (updates, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(client::watch_daemon(connection, updates));

    assert!(publisher.publish(snapshot(2, 91.0)).await);
    let arrived = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match inbox.recv().await.expect("the watcher is alive") {
                Update::Daemon(Some(snapshot)) if snapshot.revision == 2 => return snapshot,
                _ => {}
            }
        }
    })
    .await
    .expect("the property change arrived");
    assert_eq!(arrived.meter.bars[0].percent, Some(91.0));
}

/// Verify the tray detects the daemon leaving and re-reads its snapshot on return.
///
/// The test gives the watcher time to subscribe before moving the name.
#[tokio::test(flavor = "multi_thread")]
async fn the_tray_follows_the_daemon_off_and_back_onto_the_bus() {
    let bus = private_bus_or_skip!();
    let (daemon, publisher) = serve(&bus, snapshot(1, 34.0)).await;

    let connection = bus.connect().await;
    let (updates, mut inbox) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(client::watch_daemon(connection, updates));
    tokio::time::sleep(Duration::from_millis(200)).await;

    daemon.release_name(BUS_NAME).await.expect("name released");
    await_update(&mut inbox, |update| matches!(update, Update::Daemon(None))).await;

    assert!(publisher.publish(snapshot(2, 77.0)).await);
    daemon
        .request_name_with_flags(BUS_NAME, RequestNameFlags::DO_NOT_QUEUE)
        .await
        .expect("name taken again");
    await_update(
        &mut inbox,
        |update| matches!(update, Update::Daemon(Some(snapshot)) if snapshot.revision == 2),
    )
    .await;
}

/// Wait for the first update matching `wanted`, or fail the test.
async fn await_update(
    inbox: &mut tokio::sync::mpsc::UnboundedReceiver<Update>,
    wanted: impl Fn(&Update) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let update = inbox.recv().await.expect("the watcher is alive");
            if wanted(&update) {
                return;
            }
        }
    })
    .await
    .expect("the expected update arrived");
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_daemon_there_is_no_snapshot() {
    let bus = private_bus_or_skip!();
    let connection = bus.connect().await;
    // Nothing owns the name and the private bus has no activation file.
    assert!(client::initial_snapshot(&connection).await.is_none());
}

const WATCHER: &str = "org.kde.StatusNotifierWatcher";

/// Records the service name supplied by the tray at registration.
struct Watcher {
    registrations: tokio::sync::mpsc::UnboundedSender<String>,
    reply: bool,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    /// Record the item service name sent by the application.
    ///
    /// # Panics
    /// The test must retain the registration receiver.
    async fn register_status_notifier_item(&self, service: String) {
        self.registrations.send(service).expect("test is listening");
        if !self.reply {
            std::future::pending::<()>().await;
        }
    }
}

/// Claim the watcher name on the private bus and return its registration inbox.
///
/// Set `reply` to false to model a watcher disconnected with an outstanding call.
///
/// # Panics
/// The private bus must accept the watcher object and name.
async fn start_watcher(
    bus: &common::PrivateBus,
    reply: bool,
) -> (
    zbus::Connection,
    tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    let (registrations, inbox) = tokio::sync::mpsc::unbounded_channel();
    let connection = bus.connect().await;
    connection
        .object_server()
        .at(
            "/StatusNotifierWatcher",
            Watcher {
                registrations,
                reply,
            },
        )
        .await
        .unwrap();
    connection.request_name(WATCHER).await.unwrap();
    (connection, inbox)
}

/// Wait for the tray to send its registration to the watcher's inbox.
///
/// # Panics
/// The tray must register within five seconds and the inbox must stay open.
async fn registration(inbox: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> String {
    tokio::time::timeout(Duration::from_secs(5), inbox.recv())
        .await
        .expect("tray registered")
        .expect("watcher is running")
}

type Pixmaps = Vec<(i32, i32, Vec<u8>)>;

type MenuProperties = std::collections::HashMap<String, zbus::wire::OwnedVariant>;
type MenuPropertyUpdate = (Vec<(i32, MenuProperties)>, Vec<(i32, Vec<String>)>);
type MenuLayout = (i32, MenuProperties, Vec<zbus::wire::OwnedVariant>);

/// Check the label, separator and commands that the menu proxy reads while offline.
///
/// # Panics
/// The menu must have the expected properties and four rows.
async fn offline_quit_id(menu: &zbus::Proxy<'_>) -> i32 {
    let (_, (root, properties, children)): (u32, MenuLayout) = menu
        .call("GetLayout", &(0i32, -1i32, Vec::<String>::new()))
        .await
        .unwrap();
    assert_eq!(root, 0);
    assert_eq!(
        <&str>::try_from(&properties["children-display"]).unwrap(),
        "submenu"
    );
    let items = children
        .into_iter()
        .map(|child| MenuLayout::try_from(zbus::wire::Variant::from(child)).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(items.len(), 4);
    assert_eq!(
        <&str>::try_from(&items[0].1["label"]).unwrap(),
        "Token Station daemon not running"
    );
    assert!(!bool::try_from(&items[0].1["enabled"]).unwrap());
    assert_eq!(<&str>::try_from(&items[1].1["type"]).unwrap(), "separator");
    assert_eq!(<&str>::try_from(&items[2].1["label"]).unwrap(), "Refresh");
    assert_eq!(<&str>::try_from(&items[3].1["label"]).unwrap(), "Quit");
    assert!(
        items[3]
            .1
            .get("enabled")
            .is_none_or(|value| bool::try_from(value).unwrap())
    );
    items[3].0
}

/// Start the tray CLI on the private bus with process-scoped settings.
///
/// # Panics
/// The test binary must be able to spawn.
fn start_tray(bus: &common::PrivateBus) -> tokio::process::Child {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_token-station"))
        .arg("tray")
        .env("DBUS_SESSION_BUS_ADDRESS", &bus.address)
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

/// Find the SNI name owned by the tray process on the host's session bus.
///
/// # Panics
/// The private bus must be reachable and the tray must publish within five seconds.
async fn wait_for_item(host: &zbus::Connection, pid: u32) -> String {
    let dbus = zbus::fdo::DBusProxy::new(host).await.unwrap();
    let prefix = format!("org.kde.StatusNotifierItem-{pid}-");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(name) = dbus
                .list_names()
                .await
                .unwrap()
                .into_iter()
                .find(|name| name.as_str().starts_with(&prefix))
            {
                break name.to_string();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("tray published while no watcher was present")
}

/// Read SNI identity, item type, pixmaps and tooltip, then open its menu proxy.
///
/// # Panics
/// The given item must export the menu-only interface with the expected properties.
async fn open_menu<'a>(host: &zbus::Connection, name: &'a str) -> zbus::Proxy<'a> {
    let sni = zbus::Proxy::new(
        host,
        name,
        "/StatusNotifierItem",
        "org.kde.StatusNotifierItem",
    )
    .await
    .unwrap();
    let xml: String = zbus::fdo::IntrospectableProxy::builder(host)
        .destination(name)
        .path("/StatusNotifierItem")
        .build()
        .await
        .unwrap()
        .introspect()
        .await
        .unwrap();
    assert!(!xml.contains("<method name=\"Activate\""));
    assert_eq!(
        sni.get_property::<String>("Id").await.unwrap(),
        "token-station"
    );
    assert_eq!(
        sni.get_property::<String>("Title").await.unwrap(),
        "Token Station"
    );
    assert_eq!(
        sni.get_property::<String>("Category").await.unwrap(),
        "ApplicationStatus"
    );
    assert!(sni.get_property::<bool>("ItemIsMenu").await.unwrap());
    let icons: Pixmaps = sni.get_property("IconPixmap").await.unwrap();
    let attention: Pixmaps = sni.get_property("AttentionIconPixmap").await.unwrap();
    assert_eq!(icons, attention);
    for ((width, height, bytes), size) in icons.iter().zip(token_station::tray::icon::SIZES) {
        let size_px = i32::try_from(size).unwrap();
        assert_eq!((*width, *height), (size_px, size_px));
        assert_eq!(bytes.len(), (size * size * 4) as usize);
    }
    assert_eq!(icons.len(), token_station::tray::icon::SIZES.len());
    let tip: (String, Pixmaps, String, String) = sni.get_property("ToolTip").await.unwrap();
    assert_eq!(tip.2, "Token Station");
    let path: zbus::wire::OwnedObjectPath = sni.get_property("Menu").await.unwrap();
    assert_eq!(path.as_str(), "/MenuBar");
    zbus::Proxy::new(host, name, path, "com.canonical.dbusmenu")
        .await
        .unwrap()
}

/// Open the tray on a private session bus, then drive it as a desktop host.
#[tokio::test]
async fn the_tray_accepts_a_menu_click_after_the_watcher_restarts() {
    let bus = private_bus_or_skip!();
    let host = bus.connect().await;
    let mut process = start_tray(&bus);
    let name = wait_for_item(&host, process.id().unwrap()).await;

    let (watcher, mut inbox) = start_watcher(&bus, true).await;
    assert_eq!(registration(&mut inbox).await, name);
    watcher.release_name(WATCHER).await.unwrap();
    let (_restarted, mut inbox) = start_watcher(&bus, true).await;
    assert_eq!(registration(&mut inbox).await, name);

    let menu = open_menu(&host, &name).await;
    let quit = offline_quit_id(&menu).await;
    menu.call::<_, _, ()>(
        "Event",
        &(quit, "clicked", zbus::wire::Variant::from(0u8), 0u32),
    )
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(5), process.wait())
            .await
            .expect("clicked Quit stopped the tray")
            .unwrap()
            .success()
    );
}

/// Exercising the daemon lifecycle over D-Bus refreshes the menu and retires old IDs.
#[tokio::test]
async fn the_tray_publishes_a_new_layout_when_the_daemon_appears() {
    let bus = private_bus_or_skip!();
    let (_watcher, mut inbox) = start_watcher(&bus, true).await;
    let host = bus.connect().await;
    let _process = start_tray(&bus);
    let name = registration(&mut inbox).await;
    let menu = open_menu(&host, &name).await;
    let mut changes = menu.receive_signal("LayoutUpdated").await.unwrap();
    let offline_quit = offline_quit_id(&menu).await;

    let (_daemon, _publisher) = serve(&bus, snapshot(1, 34.0)).await;
    let quit = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(signal) = changes.next().await {
            let (signaled_revision, parent): (u32, i32) = signal.body().deserialize().unwrap();
            assert_eq!(parent, 0);
            let (revision, (_, _, children)): (u32, MenuLayout) = menu
                .call("GetLayout", &(0i32, -1i32, vec!["label"]))
                .await
                .unwrap();
            assert!(revision >= signaled_revision);
            let (quit, _, _) = MenuLayout::try_from(children.into_iter().last().unwrap()).unwrap();
            if quit != offline_quit {
                return quit;
            }
        }
        panic!("tray menu signal stream ended");
    })
    .await
    .expect("tray published the daemon's layout");
    let click_data = zbus::wire::Variant::from(0u8);
    let events = [
        (offline_quit, "clicked", &click_data, 0u32),
        (quit, "opened", &click_data, 0u32),
    ];
    let missing: Vec<i32> = menu.call("EventGroup", &events.as_slice()).await.unwrap();
    assert_eq!(missing, [offline_quit]);
}

/// Keep the tray alive if the first watcher disconnects before replying.
#[tokio::test]
async fn the_tray_survives_a_watcher_that_disconnects_during_registration() {
    let bus = private_bus_or_skip!();
    let (watcher, mut inbox) = start_watcher(&bus, false).await;
    let _tray = start_tray(&bus);
    let name = registration(&mut inbox).await;
    watcher.close().await.unwrap();

    let (_restarted, mut inbox) = start_watcher(&bus, true).await;
    assert_eq!(registration(&mut inbox).await, name);
}

/// Check property, unchanged-menu and layout updates through a private bus.
///
/// # Panics
/// The tray must register and produce the expected signals and revisions.
#[tokio::test]
async fn the_tray_emits_only_changed_menu_properties() {
    let bus = private_bus_or_skip!();
    let (_watcher, mut inbox) = start_watcher(&bus, true).await;
    let (daemon, publisher) = serve(&bus, snapshot(1, 34.0)).await;
    let host = bus.connect().await;
    let _process = start_tray(&bus);
    let name = registration(&mut inbox).await;
    let menu = open_menu(&host, &name).await;
    let mut changes = menu.receive_all_signals().await.unwrap();
    let (revision, (_, _, children)) = tray_layout(&menu).await;
    let row_id = children
        .into_iter()
        .map(|child| MenuLayout::try_from(child).unwrap())
        .find(|(_, props, _)| {
            props
                .get("label")
                .is_some_and(|label| <&str>::try_from(label).unwrap().contains("34%"))
        })
        .unwrap()
        .0;

    assert!(publisher.publish(snapshot(2, 45.0)).await);
    let signal = next_menu_signal(&mut changes).await;
    assert_label_update(&signal, row_id);
    assert_eq!(tray_layout(&menu).await.0, revision);

    let sni = zbus::Proxy::new(
        &host,
        name.as_str(),
        "/StatusNotifierItem",
        "org.kde.StatusNotifierItem",
    )
    .await
    .unwrap();
    let mut icons = sni.receive_signal("NewIcon").await.unwrap();
    let mut same_menu = snapshot(3, 45.0);
    same_menu.meter.bars[0].percent = Some(64.0);
    assert!(publisher.publish(same_menu).await);
    next_menu_signal(&mut icons).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), changes.next())
            .await
            .is_err()
    );
    assert_eq!(tray_layout(&menu).await.0, revision);

    daemon.release_name(BUS_NAME).await.unwrap();
    let signal = next_menu_signal(&mut changes).await;
    assert_eq!(signal.header().member().unwrap().as_str(), "LayoutUpdated");
    assert_eq!(
        signal.body().deserialize::<(u32, i32)>().unwrap(),
        (revision + 1, 0)
    );
    assert_eq!(tray_layout(&menu).await.0, revision + 1);
}

/// Check that the signal carries only the new usage label for the given row ID.
///
/// # Panics
/// The signal must have the dbusmenu property update shape and the expected payload.
fn assert_label_update(signal: &zbus::Message, row_id: i32) {
    assert_eq!(
        signal.header().member().unwrap().as_str(),
        "ItemsPropertiesUpdated"
    );
    let (updated, removed): MenuPropertyUpdate = signal.body().deserialize().unwrap();
    assert!(removed.is_empty());
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].0, row_id);
    assert_eq!(updated[0].1.len(), 1);
    assert!(
        <&str>::try_from(&updated[0].1["label"])
            .unwrap()
            .contains("45%")
    );
}

/// Return the menu proxy's root layout and revision, requesting only label properties.
///
/// # Panics
/// The menu must reply with a valid layout.
async fn tray_layout(menu: &zbus::Proxy<'_>) -> (u32, MenuLayout) {
    menu.call("GetLayout", &(0i32, -1i32, vec!["label"]))
        .await
        .unwrap()
}

/// Return the next message from the supplied signal stream.
///
/// # Panics
/// The stream must yield a signal within five seconds.
async fn next_menu_signal(signals: &mut zbus::proxy::SignalStream<'_>) -> zbus::Message {
    tokio::time::timeout(Duration::from_secs(5), signals.next())
        .await
        .expect("tray sent a signal")
        .expect("signal stream still open")
}
