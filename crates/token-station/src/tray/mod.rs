//! `token-station tray`: a `StatusNotifierItem` for desktops with no native front end.
//!
//! The tray owns no data. It follows the daemon's snapshot and the desktop colour
//! scheme, and redraws the meter only when one of those actually changes.

pub mod client;
mod dbusmenu;
pub mod icon;
pub mod menu;
pub mod palette;
pub mod portal;
mod sni;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use ts_core::{Level, ProviderState, Snapshot};
use zbus::fdo::{RequestNameFlags, RequestNameReply};

use crate::clock::{Clock, system_clock};
use crate::tray::client::Update;
use crate::tray::dbusmenu::MenuItem;
use crate::tray::icon::BarSpec;
use crate::tray::palette::ColorScheme;

/// Item id, stable across sessions.
pub const ITEM_ID: &str = "token-station";
/// Name the tray owns, so a second one exits instead of stacking up a
/// second icon: `setup` starts a tray and the autostart entry starts one too.
pub const TRAY_BUS_NAME: &str = "dev.soldunov.TokenStation.Tray";
/// Object `uninstall` calls to ask the tray to quit.
pub const TRAY_OBJECT_PATH: &str = "/dev/soldunov/TokenStation/Tray";
/// Its interface; internal, and not part of `docs/dbus-api.md`.
pub const TRAY_INTERFACE_NAME: &str = "dev.soldunov.TokenStation.Tray1";
/// How often the countdowns in the tooltip and the menu are refreshed.
const TICK: Duration = Duration::from_secs(60);

/// What a menu item asks the run loop to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Refresh,
    Quit,
}

/// The `StatusNotifierItem`.
pub struct TokenStationTray {
    snapshot: Option<Box<Snapshot>>,
    scheme: ColorScheme,
    /// Pixmaps for the bars and scheme in `rendered`.
    icons: Arc<[icon::Pixmap]>,
    /// What `icons` was drawn from, so an unchanged meter costs no redraw.
    rendered: (Vec<BarSpec>, ColorScheme),
    actions: UnboundedSender<Action>,
    clock: Clock,
}

impl TokenStationTray {
    /// Build a tray for the initial snapshot and color scheme.
    /// The action sender forwards menu commands and the clock supplies countdowns.
    pub fn new(
        snapshot: Option<Box<Snapshot>>,
        scheme: ColorScheme,
        actions: UnboundedSender<Action>,
        clock: Clock,
    ) -> TokenStationTray {
        let mut tray = TokenStationTray {
            snapshot,
            scheme,
            icons: Arc::from([]),
            rendered: (Vec::new(), scheme),
            actions,
            clock,
        };
        tray.redraw();
        tray
    }

    /// Bars the current snapshot asks for.
    fn specs(&self) -> Vec<BarSpec> {
        icon::bar_specs(self.snapshot.as_ref().map(|s| &s.meter))
    }

    /// Draw the pixmaps, unconditionally.
    fn redraw(&mut self) {
        let specs = self.specs();
        self.icons = icon::render_all(&specs, self.scheme).into();
        self.rendered = (specs, self.scheme);
    }

    /// Draw only when the meter or the scheme moved.
    fn redraw_if_stale(&mut self) {
        if self.rendered != (self.specs(), self.scheme) {
            self.redraw();
        }
    }

    /// Apply one watcher update.
    pub fn apply(&mut self, update: Update) {
        match update {
            Update::Daemon(snapshot) => self.snapshot = snapshot,
            Update::Scheme(scheme) => self.scheme = scheme,
        }
        self.redraw_if_stale();
    }

    /// Does any provider carry usable numbers?
    fn has_data(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.providers.iter().any(|provider| {
                matches!(provider.state, ProviderState::Ok | ProviderState::Stale)
                    && !provider.windows.is_empty()
            })
        })
    }

    /// Worst level across the meter bars.
    fn level(&self) -> Level {
        self.snapshot
            .as_ref()
            .map(|snapshot| snapshot.meter.level)
            .unwrap_or_default()
    }

    /// Map the worst level and data availability to the `StatusNotifierItem` status.
    fn status(&self) -> &'static str {
        match (self.level(), self.has_data()) {
            (Level::Critical, _) => "NeedsAttention",
            (_, false) => "Passive",
            _ => "Active",
        }
    }

    /// Format the tooltip text using the current snapshot and clock.
    fn tooltip_description(&self) -> String {
        menu::tooltip_description(self.snapshot.as_deref(), (self.clock)())
    }

    /// Build the flat menu from the snapshot, with usage before token counts and commands.
    fn menu(&self) -> Vec<MenuItem> {
        let text = menu::menu_text(self.snapshot.as_deref(), (self.clock)());
        let mut items: Vec<_> = text
            .usage
            .iter()
            .map(|line| MenuItem::label(line))
            .collect();
        if !text.tokens.is_empty() {
            items.push(MenuItem::Separator);
            items.extend(text.tokens.iter().map(|line| MenuItem::label(line)));
        }
        items.push(MenuItem::Separator);
        items.push(MenuItem::Command("Refresh", Action::Refresh));
        items.push(MenuItem::Command("Quit", Action::Quit));
        items
    }
}

/// The tray's own tiny interface: one method, so `uninstall` can stop it.
pub struct TrayControl {
    actions: UnboundedSender<Action>,
}

#[zbus::interface(name = "dev.soldunov.TokenStation.Tray1")]
impl TrayControl {
    /// Leave the run loop, exactly as the "Quit" menu item does.
    fn quit(&self) {
        let _ = self.actions.send(Action::Quit);
    }
}

/// Serve the quit control on the connection using the given action sender.
///
/// Returns false when another process owns the tray name.
///
/// # Errors
/// Returns an error if the object cannot be served or the bus rejects the request.
async fn claim_tray_name(
    connection: &zbus::Connection,
    actions: UnboundedSender<Action>,
) -> anyhow::Result<bool> {
    connection
        .object_server()
        .at(TRAY_OBJECT_PATH, TrayControl { actions })
        .await?;
    let reply = connection
        .request_name_with_flags(TRAY_BUS_NAME, RequestNameFlags::DO_NOT_QUEUE)
        .await;
    match reply {
        Ok(RequestNameReply::PrimaryOwner) => Ok(true),
        Ok(_) | Err(zbus::Error::NameTaken) => Ok(false),
        Err(error) => Err(anyhow::Error::new(error).context("cannot request the tray's bus name")),
    }
}

/// Run the tray until "Quit" or a fatal bus error.
///
/// The timer refreshes countdowns between snapshots while the tray caches icons.
///
/// # Errors
///
/// Returns an error when there is no session bus, when asking for the tray's own
/// bus name fails, or when the `StatusNotifierItem` cannot be published. Finding
/// another tray already running is not an error: this one returns instead.
pub async fn run() -> anyhow::Result<()> {
    let connection = zbus::Connection::session()
        .await
        .context("no session bus; the tray needs a desktop session")?;

    let (updates, mut inbox) = unbounded_channel();
    let (actions, mut commands) = unbounded_channel();
    if !claim_tray_name(&connection, actions.clone()).await? {
        tracing::info!("a Token Station tray is already running; leaving it to it");
        return Ok(());
    }

    let scheme = portal::read_scheme(&connection).await.unwrap_or_default();
    let snapshot = client::initial_snapshot(&connection).await;
    let mut tray = TokenStationTray::new(snapshot, scheme, actions, system_clock());
    let handle = sni::TrayService::start(&tray)
        .await
        .context("cannot publish the StatusNotifierItem on this session bus")?;

    tokio::spawn(client::watch_daemon(connection.clone(), updates.clone()));
    tokio::spawn(client::watch_scheme(connection.clone(), updates));

    let mut ticker = tokio::time::interval(TICK);
    loop {
        tokio::select! {
            Some(update) = inbox.recv() => {
                tray.apply(update);
            }
            Some(action) = commands.recv() => {
                if action == Action::Quit {
                    break;
                }
                spawn_refresh(connection.clone());
                continue;
            }
            _ = ticker.tick() => {}
            else => break,
        }
        if let Err(error) = handle.update(&tray).await {
            tracing::warn!(%error, "cannot update the StatusNotifierItem");
        }
    }
    handle.shutdown().await;
    Ok(())
}

/// Refresh off the run loop, so a slow daemon never freezes the menu.
fn spawn_refresh(connection: zbus::Connection) {
    tokio::spawn(async move {
        if let Err(error) = client::request_refresh(&connection).await {
            tracing::warn!(%error, "refresh failed");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::fixed_clock;
    use tokio::sync::mpsc::UnboundedReceiver;

    const NOW: i64 = 1_790_596_800;

    fn fixture(name: &str) -> Snapshot {
        let json = std::fs::read_to_string(format!(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/fixtures/{}.json"),
            name
        ))
        .expect("fixture reads");
        serde_json::from_str(&json).expect("fixture parses")
    }

    fn tray(name: Option<&str>) -> (TokenStationTray, UnboundedReceiver<Action>) {
        let (actions, rx) = unbounded_channel();
        let snapshot = name.map(|name| Box::new(fixture(name)));
        (
            TokenStationTray::new(snapshot, ColorScheme::Light, actions, fixed_clock(NOW)),
            rx,
        )
    }

    /// Check the SNI status for usable, critical, loading and missing snapshots.
    #[test]
    fn the_status_follows_the_worst_level() {
        assert_eq!(tray(Some("snapshot-ok")).0.status(), "Active");
        assert_eq!(
            tray(Some("snapshot-near-limit")).0.status(),
            "NeedsAttention"
        );
        assert_eq!(tray(Some("snapshot-loading")).0.status(), "Passive");
        assert_eq!(tray(None).0.status(), "Passive");
    }

    /// Check the tooltip prefix and menu item count for a populated snapshot.
    #[test]
    fn the_tooltip_and_menu_come_from_the_snapshot() {
        let (tray, _rx) = tray(Some("snapshot-ok"));
        let tip = tray.tooltip_description();
        assert!(tip.starts_with("Claude Code · Session 34%"), "{tip:?}");
        assert_eq!(tray.menu().len(), 6 + 1 + 2 + 1 + 2);
    }

    /// Check the offline label, separator and commands without a daemon snapshot.
    #[test]
    fn without_a_daemon_the_menu_says_so_and_still_offers_the_commands() {
        let (tray, _rx) = tray(None);
        assert_eq!(tray.tooltip_description(), menu::DAEMON_OFFLINE);
        assert_eq!(tray.menu().len(), 4);
    }

    /// Verify that the tray redraws only when the snapshot changes the meter.
    #[test]
    fn a_new_snapshot_with_the_same_meter_does_not_redraw() {
        let (mut tray, _rx) = tray(Some("snapshot-ok"));
        let before = Arc::clone(&tray.icons);
        let rendered = tray.rendered.clone();

        let mut same_meter = fixture("snapshot-ok");
        same_meter.revision = 99;
        tray.apply(Update::Daemon(Some(Box::new(same_meter))));
        assert_eq!(tray.rendered, rendered);
        assert_eq!(tray.icons, before);

        tray.apply(Update::Daemon(Some(Box::new(fixture(
            "snapshot-near-limit",
        )))));
        assert_ne!(tray.icons, before);
    }

    #[test]
    fn switching_the_colour_scheme_redraws() {
        let (mut tray, _rx) = tray(Some("snapshot-ok"));
        let before = tray.icons.clone();
        tray.apply(Update::Scheme(ColorScheme::Dark));
        assert_ne!(tray.icons, before);
        assert_eq!(tray.rendered.1, ColorScheme::Dark);
        // Applying the same scheme again is a no-op.
        let after = tray.icons.clone();
        tray.apply(Update::Scheme(ColorScheme::Dark));
        assert_eq!(tray.icons, after);
    }

    /// Check the empty bars and passive status when the daemon vanishes.
    #[test]
    fn losing_the_daemon_falls_back_to_the_empty_meter() {
        let (mut tray, _rx) = tray(Some("snapshot-ok"));
        tray.apply(Update::Daemon(None));
        assert_eq!(tray.status(), "Passive");
        assert_eq!(tray.rendered.0.len(), 2);
        assert!(tray.rendered.0.iter().all(|bar| bar.percent.is_none()));
    }

    /// Check that the menu escapes underscores in provider names.
    #[test]
    fn underscores_in_labels_are_not_read_as_mnemonics() {
        let mut snapshot = fixture("snapshot-ok");
        snapshot.providers[0].name = "Claude_Code".into();
        let (actions, _rx) = unbounded_channel();
        let tray = TokenStationTray::new(
            Some(Box::new(snapshot)),
            ColorScheme::Light,
            actions,
            fixed_clock(NOW),
        );
        let labels = menu::menu_text(tray.snapshot.as_deref(), NOW);
        assert!(labels.usage[0].contains("Claude_Code"));
        assert_eq!(
            tray.menu()[0],
            MenuItem::Label("Claude__Code · Max 20x".into())
        );
    }
}
