//! The menu-only `StatusNotifierItem` presented to KDE and GNOME shell hosts.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::StreamExt;
use tokio::task::JoinHandle;
use zbus::fdo;
use zbus::names::UniqueName;
use zbus::object_server::{InterfaceRef, SignalEmitter};
use zbus::proxy::{CacheProperties, OwnerChangedStream};
use zbus::wire::ObjectPath;
use zbus::{Connection, Proxy};

use super::dbusmenu::{DbusMenu, MENU_PATH, MenuChange};
use super::icon::Pixmap;
use super::{ITEM_ID, TokenStationTray, menu};

const ITEM_PATH: &str = "/StatusNotifierItem";
const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
static NEXT_ITEM: AtomicUsize = AtomicUsize::new(1);

type IconPixmap<'a> = (i32, i32, &'a [u8]);
type ToolTip<'a> = (&'a str, Vec<IconPixmap<'a>>, &'a str, &'a str);

/// The published SNI properties. Menu-only items omit Activate from introspection
/// so GNOME opens the menu immediately and older Plasma can fall back to Menu.
struct StatusNotifierItem {
    status: &'static str,
    icons: Arc<[Pixmap]>,
    description: String,
}

impl StatusNotifierItem {
    /// Capture the tray's properties, sharing the pre-rendered icons.
    fn new(tray: &TokenStationTray) -> Self {
        Self {
            status: tray.status(),
            icons: Arc::clone(&tray.icons),
            description: tray.tooltip_description(),
        }
    }
}

#[expect(
    clippy::unused_self,
    reason = "zbus requires a receiver on exported methods and properties"
)]
#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl StatusNotifierItem {
    /// Request a self-rendered menu at the given coordinates.
    ///
    /// # Errors
    /// The desktop renders the menu from `Menu`, so this returns `UnknownMethod`.
    fn context_menu(&self, x: i32, y: i32) -> fdo::Result<()> {
        let _ = (x, y);
        Err(fdo::Error::UnknownMethod(
            "Not supported, please use `menu`".into(),
        ))
    }

    /// Acknowledge secondary activation at the given coordinates.
    fn secondary_activate(&self, x: i32, y: i32) {
        let _ = (x, y);
    }

    /// Acknowledge a desktop activation token. Menu commands do not open windows.
    fn provide_xdg_activation_token(&self, token: &str) {
        let _ = token;
    }

    /// Acknowledge scrolling by the given delta and orientation.
    ///
    /// # Errors
    /// Rejects requests with an unknown orientation.
    fn scroll(&self, delta: i32, orientation: &str) -> fdo::Result<()> {
        let _ = delta;
        match orientation {
            "Horizontal" | "Vertical" | "horizontal" | "vertical" => Ok(()),
            _ => Err(fdo::Error::InvalidArgs("unknown scroll orientation".into())),
        }
    }

    /// Classify the item as application status.
    #[zbus(property)]
    fn category(&self) -> &'static str {
        "ApplicationStatus"
    }

    /// Return the stable application identifier.
    #[zbus(property)]
    fn id(&self) -> &'static str {
        ITEM_ID
    }

    /// Return the application title.
    #[zbus(property)]
    fn title(&self) -> &'static str {
        menu::TITLE
    }

    /// Return the current item status.
    #[zbus(property)]
    fn status(&self) -> &'static str {
        self.status
    }

    /// Return the associated window ID. The tray has no window.
    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }

    /// Report that the tray uses a pixmap instead of a themed icon.
    #[zbus(property)]
    fn icon_name(&self) -> &'static str {
        ""
    }

    /// Return the extra icon search path. The default search path suffices.
    #[zbus(property)]
    fn icon_theme_path(&self) -> &'static str {
        ""
    }

    /// Return the rendered meter at every supported size in ARGB32 network order.
    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<IconPixmap<'_>> {
        self.icons
            .iter()
            .map(|icon| {
                let size = i32::try_from(icon.size).unwrap_or(i32::MAX);
                (size, size, icon.argb.as_slice())
            })
            .collect()
    }

    /// Return the attention icon name. Attention uses the meter pixmaps.
    #[zbus(property)]
    fn attention_icon_name(&self) -> &'static str {
        ""
    }

    /// Return the same meter in the `NeedsAttention` state.
    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Vec<IconPixmap<'_>> {
        self.icon_pixmap()
    }

    /// Report that the tray has no attention animation.
    #[zbus(property)]
    fn attention_movie_name(&self) -> &'static str {
        ""
    }

    /// Return the overlay icon name. The tray uses no overlay.
    #[zbus(property)]
    fn overlay_icon_name(&self) -> &'static str {
        ""
    }

    /// Return the overlay pixmaps. The tray uses no overlay.
    #[zbus(property)]
    fn overlay_icon_pixmap(&self) -> Vec<IconPixmap<'_>> {
        Vec::new()
    }

    /// Return the tooltip title and text, with no tooltip icon.
    #[zbus(property)]
    fn tool_tip(&self) -> ToolTip<'_> {
        ("", Vec::new(), menu::TITLE, &self.description)
    }

    /// Tell the host to open the native menu when the item is activated.
    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        true
    }

    /// Return the path of the menu served on this connection.
    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'_> {
        ObjectPath::from_static_str_unchecked(MENU_PATH)
    }

    /// Describe the SNI signal for a title change.
    ///
    /// # Errors
    /// Returns an error if the emitter cannot send the signal.
    #[zbus(signal)]
    async fn new_title(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Notify hosts to fetch the meter icon again.
    ///
    /// # Errors
    /// Returns an error if the emitter cannot send the signal.
    #[zbus(signal)]
    async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Notify hosts to fetch the attention icon again.
    ///
    /// # Errors
    /// Returns an error if the emitter cannot send the signal.
    #[zbus(signal)]
    async fn new_attention_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Describe the SNI signal for an overlay icon change.
    ///
    /// # Errors
    /// Returns an error if the emitter cannot send the signal.
    #[zbus(signal)]
    async fn new_overlay_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Notify hosts to fetch the tooltip again.
    ///
    /// # Errors
    /// Returns an error if the emitter cannot send the signal.
    #[zbus(signal)]
    async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Tell hosts the new item status.
    ///
    /// # Errors
    /// Returns an error if the emitter cannot send the signal.
    #[zbus(signal)]
    async fn new_status(emitter: &SignalEmitter<'_>, status: &str) -> zbus::Result<()>;

    /// Describe the Ayatana signal carrying a replacement icon search path.
    ///
    /// # Errors
    /// Returns an error if the emitter cannot send the signal.
    #[zbus(signal)]
    async fn new_icon_theme_path(
        emitter: &SignalEmitter<'_>,
        icon_theme_path: &str,
    ) -> zbus::Result<()>;
}

/// Owns the tray's session bus connection and its watcher registration task.
pub(super) struct TrayService {
    connection: Connection,
    watcher: JoinHandle<()>,
    item: InterfaceRef<StatusNotifierItem>,
    menu: InterfaceRef<DbusMenu>,
}

impl TrayService {
    /// Export the tray's item and menu and stay ready for a watcher to appear or restart.
    ///
    /// # Errors
    /// Returns an error for bus failures or rejected registrations. During desktop
    /// startup the watcher may be absent or disconnect before replying. The tray
    /// stays online in either case to register when a new watcher owns the name.
    pub(super) async fn start(tray: &TokenStationTray) -> zbus::Result<Self> {
        let connection = zbus::connection::Builder::session()
            .serve_at(ITEM_PATH, StatusNotifierItem::new(tray))
            .serve_at(MENU_PATH, DbusMenu::new(tray))
            .build()
            .await?;
        let item = connection.object_server().interface(ITEM_PATH).await?;
        let menu = connection.object_server().interface(MENU_PATH).await?;
        let proxy = zbus::proxy::Builder::<Proxy<'_>>::new(&connection)
            .destination(WATCHER)
            .path(WATCHER_PATH)
            .interface(WATCHER)
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        let owners = proxy.receive_owner_changed().await?;
        let name = format!(
            "org.kde.StatusNotifierItem-{}-{}",
            std::process::id(),
            NEXT_ITEM.fetch_add(1, Ordering::Relaxed)
        );
        connection.request_name(name.as_str()).await?;
        let owner = match register(&proxy, &name).await {
            Ok(owner) => owner,
            Err(error) => match fdo::Error::from(error) {
                fdo::Error::ServiceUnknown(_) | fdo::Error::NoReply(_) => None,
                error => return Err(error.into()),
            },
        };
        let watcher = tokio::spawn(watch(proxy, owners, name, owner));
        Ok(Self {
            connection,
            watcher,
            item,
            menu,
        })
    }

    /// Publish the supplied tray state and signal changes to the SNI and its menu.
    /// Returns success once any required signals have been sent.
    ///
    /// # Errors
    /// Returns an error if an interface signal cannot be sent.
    pub(super) async fn update(&self, tray: &TokenStationTray) -> zbus::Result<()> {
        let next = StatusNotifierItem::new(tray);
        let mut item = self.item.get_mut().await;
        let status_changed = next.status != item.status;
        let icons_changed = !Arc::ptr_eq(&next.icons, &item.icons) && next.icons != item.icons;
        let tooltip_changed = next.description != item.description;
        *item = next;
        drop(item);

        let mut menu = self.menu.get_mut().await;
        let (menu_change, menu_status_changed) = menu.update(tray);
        drop(menu);

        let emitter = self.item.signal_emitter();
        if status_changed {
            StatusNotifierItem::new_status(emitter, tray.status()).await?;
        }
        if icons_changed {
            StatusNotifierItem::new_icon(emitter).await?;
            StatusNotifierItem::new_attention_icon(emitter).await?;
        }
        if tooltip_changed {
            StatusNotifierItem::new_tool_tip(emitter).await?;
        }
        let emitter = self.menu.signal_emitter();
        if menu_status_changed {
            self.menu.get().await.status_changed(emitter).await?;
        }
        match menu_change {
            MenuChange::Unchanged => Ok(()),
            MenuChange::Layout(revision) => DbusMenu::layout_updated(emitter, revision, 0).await,
            MenuChange::Properties { updated, removed } => {
                DbusMenu::items_properties_updated(emitter, updated, removed).await
            }
        }
    }

    /// Stop watching and close the exported item's session bus connection.
    pub(super) async fn shutdown(self) {
        self.watcher.abort();
        if let Err(error) = self.connection.close().await {
            tracing::debug!(%error, "cannot close the tray's session bus connection");
        }
    }
}

/// Register the item name with the watcher proxy and return the owner that replied.
///
/// # Errors
/// Returns an error when the watcher is absent or rejects registration.
async fn register(proxy: &Proxy<'_>, name: &str) -> zbus::Result<Option<UniqueName<'static>>> {
    let reply = proxy
        .call_method("RegisterStatusNotifierItem", &(name,))
        .await?;
    Ok(reply.header().sender().map(UniqueName::to_owned))
}

/// Re-register the item name whenever the proxy's watcher owner changes.
/// The initial owner lets us skip a duplicate notification received during startup.
async fn watch(
    proxy: Proxy<'static>,
    mut owners: OwnerChangedStream<'static>,
    name: String,
    mut registered: Option<UniqueName<'static>>,
) {
    while let Some(owner) = owners.next().await {
        if owner == registered {
            continue;
        }
        registered = if owner.is_some() {
            match register(&proxy, &name).await {
                Ok(owner) => owner,
                Err(error) => {
                    tracing::debug!(%error, "cannot register with the new StatusNotifierWatcher");
                    None
                }
            }
        } else {
            None
        };
    }
}
