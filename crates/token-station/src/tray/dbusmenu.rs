//! The native dbusmenu interface for Token Station's flat tray menu.

use std::collections::HashMap;

use tokio::sync::mpsc::UnboundedSender;
use zbus::fdo;
use zbus::object_server::{ResponseDispatchNotifier, SignalEmitter};
use zbus::wire::{OwnedVariant, Str, Variant};

use super::{Action, TokenStationTray};

pub(super) const MENU_PATH: &str = "/MenuBar";
type Properties = HashMap<String, OwnedVariant>;
type Layout = (i32, Properties, Vec<Variant<'static>>);
type Event = (i32, String, OwnedVariant, u32);

/// One row of the flat menu, with defaults supplied by the host.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum MenuItem {
    Label(String),
    Separator,
    Command(&'static str, Action),
}

impl MenuItem {
    /// Build a disabled row. Escape underscores in its text so they display literally.
    pub(super) fn label(text: &str) -> Self {
        Self::Label(text.replace('_', "__"))
    }

    /// Return the requested non-default properties for this row.
    fn properties(&self, names: &[String]) -> Properties {
        match self {
            Self::Label(text) => [
                ("label", Str::from(text.clone()).into()),
                ("enabled", false.into()),
            ]
            .into_iter()
            .filter(|(name, _)| names.is_empty() || names.iter().any(|wanted| wanted == name))
            .map(|(name, value)| (name.into(), value))
            .collect(),
            Self::Separator => properties(names, "type", "separator"),
            Self::Command(text, _) => properties(names, "label", text),
        }
    }
}

/// Return one string property if the caller requested its name or all properties.
fn properties(names: &[String], name: &str, value: &str) -> Properties {
    if names.is_empty() || names.iter().any(|wanted| wanted == name) {
        HashMap::from([(name.into(), Str::from(value.to_owned()).into())])
    } else {
        HashMap::new()
    }
}

/// The menu state published to hosts. Zero always identifies the root.
pub(super) struct DbusMenu {
    items: Vec<MenuItem>,
    revision: u32,
    offset: i32,
    status: &'static str,
    actions: UnboundedSender<Action>,
}

impl DbusMenu {
    /// Prepare revision zero using the given tray model and action channel.
    pub(super) fn new(tray: &TokenStationTray) -> Self {
        Self {
            items: tray.menu(),
            revision: 0,
            offset: 0,
            status: menu_status(tray),
            actions: tray.actions.clone(),
        }
    }

    /// Publish the tray's next menu revision. A row-count change expires old row IDs.
    /// Returns whether the menu status changed.
    pub(super) fn update(&mut self, tray: &TokenStationTray) -> bool {
        let items = tray.menu();
        let offset = if items.len() == self.items.len() {
            self.offset
        } else {
            let old_count = i32::try_from(self.items.len()).unwrap_or(i32::MAX);
            let new_count = i32::try_from(items.len()).unwrap_or(i32::MAX);
            self.offset
                .checked_add(old_count.saturating_add(1))
                .filter(|offset| *offset <= i32::MAX - new_count)
                .unwrap_or(0)
        };
        let status = menu_status(tray);
        let status_changed = status != self.status;
        *self = Self {
            items,
            revision: self.revision.wrapping_add(1),
            offset,
            status,
            actions: self.actions.clone(),
        };
        status_changed
    }

    /// Return the revision hosts read through `GetLayout`.
    pub(super) fn revision(&self) -> u32 {
        self.revision
    }

    /// Resolve a live leaf ID to a row, rejecting stale IDs and the root.
    fn item(&self, id: i32) -> Option<&MenuItem> {
        id.checked_sub(self.offset)?
            .checked_sub(1)
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| self.items.get(index))
    }

    /// Iterate over leaves in display order, with their current IDs.
    fn children(&self) -> impl Iterator<Item = (i32, &MenuItem)> {
        (self.offset.saturating_add(1)..=i32::MAX).zip(&self.items)
    }

    /// Return the requested properties for a live ID, including the root.
    fn item_properties(&self, id: i32, names: &[String]) -> Option<Properties> {
        if id == 0 {
            Some(properties(names, "children-display", "submenu"))
        } else {
            self.item(id).map(|item| item.properties(names))
        }
    }

    /// Resolve an event on a live ID to its action, if any.
    ///
    /// # Errors
    /// The root cannot be clicked and stale IDs are invalid.
    fn action(&self, id: i32, event: &str) -> fdo::Result<Option<Action>> {
        match (id, self.item(id), event) {
            (0, _, "clicked") => Err(fdo::Error::InvalidArgs(
                "root menu item is not clickable".into(),
            )),
            (0, _, _) => Ok(None),
            (_, Some(MenuItem::Command(_, action)), "clicked") => Ok(Some(*action)),
            (_, Some(_), _) => Ok(None),
            _ => Err(unknown_id()),
        }
    }
}

/// Translate the tray's attention state to the menu's status property.
fn menu_status(tray: &TokenStationTray) -> &'static str {
    if tray.status() == "NeedsAttention" {
        "notice"
    } else {
        "normal"
    }
}

/// Return the D-Bus error for a stale or unknown menu ID.
fn unknown_id() -> fdo::Error {
    fdo::Error::InvalidArgs("id not found".into())
}

#[expect(
    clippy::unused_self,
    reason = "zbus requires a receiver on exported properties"
)]
#[zbus::interface(name = "com.canonical.dbusmenu")]
impl DbusMenu {
    /// Read the revision and the layout at `parent_id`, filtered by depth and property names.
    ///
    /// # Errors
    /// Returns an error when the parent ID is unknown.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "zbus deserializes property names as an owned array"
    )]
    fn get_layout(
        &self,
        parent_id: i32,
        recursion_depth: i32,
        property_names: Vec<String>,
    ) -> fdo::Result<(u32, Layout)> {
        let properties = self
            .item_properties(parent_id, &property_names)
            .ok_or_else(unknown_id)?;
        let children = if parent_id == 0 && recursion_depth != 0 {
            self.children()
                .map(|(id, item)| {
                    Variant::from((
                        id,
                        item.properties(&property_names),
                        Vec::<Variant<'static>>::new(),
                    ))
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok((self.revision, (parent_id, properties, children)))
    }

    /// Read selected properties for the requested IDs. An empty ID list selects the whole menu.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "zbus deserializes property names as an owned array"
    )]
    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        property_names: Vec<String>,
    ) -> Vec<(i32, Properties)> {
        let ids = if ids.is_empty() {
            std::iter::once(0)
                .chain(self.children().map(|(id, _)| id))
                .collect()
        } else {
            ids
        };
        ids.into_iter()
            .filter_map(|id| {
                self.item_properties(id, &property_names)
                    .map(|props| (id, props))
            })
            .collect()
    }

    /// Read one explicitly set property from a menu row by its ID and property name.
    ///
    /// # Errors
    /// Returns an error if the ID or requested property is absent.
    fn get_property(&self, id: i32, name: String) -> fdo::Result<OwnedVariant> {
        self.item_properties(id, &[name])
            .ok_or_else(unknown_id)?
            .into_values()
            .next()
            .ok_or_else(|| fdo::Error::InvalidArgs("property not found".into()))
    }

    /// Dispatch an event for a menu ID after replying on the connection.
    /// The event payload and timestamp carry no data used by Token Station.
    ///
    /// # Errors
    /// Returns an error if the ID is unknown or the event clicks the root.
    fn event(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        id: i32,
        event_id: &str,
        data: Variant<'_>,
        timestamp: u32,
    ) -> fdo::Result<ResponseDispatchNotifier<()>> {
        let _ = (data, timestamp);
        let action = self.action(id, event_id)?;
        let actions = self.actions.clone();
        Ok(ResponseDispatchNotifier::followed_by(
            (),
            connection,
            async move {
                if let Some(action) = action {
                    let _ = actions.send(action);
                }
            },
        ))
    }

    /// Dispatch a group of events after replying on the connection with any unknown IDs.
    ///
    /// # Errors
    /// Returns an error for an empty group, a root click, or a group with no live IDs.
    fn event_group(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        events: Vec<Event>,
    ) -> fdo::Result<ResponseDispatchNotifier<Vec<i32>>> {
        let mut missing = Vec::new();
        let mut commands = Vec::new();
        let event_count = events.len();
        for (id, event, _, _) in events {
            if id != 0 && self.item(id).is_none() {
                missing.push(id);
            } else {
                commands.extend(self.action(id, &event)?);
            }
        }
        if missing.len() == event_count {
            return Err(fdo::Error::InvalidArgs(
                "no known items in event group".into(),
            ));
        }
        let actions = self.actions.clone();
        Ok(ResponseDispatchNotifier::followed_by(
            missing,
            connection,
            async move {
                for action in commands {
                    let _ = actions.send(action);
                }
            },
        ))
    }

    /// Acknowledge that a host is about to show a live menu ID.
    ///
    /// # Errors
    /// Returns an error for an unknown ID.
    fn about_to_show(&self, id: i32) -> fdo::Result<bool> {
        if id == 0 || self.item(id).is_some() {
            Ok(false)
        } else {
            Err(unknown_id())
        }
    }

    /// Return the list of missing IDs when the host is about to show a group.
    ///
    /// # Errors
    /// Returns an error when every ID in a nonempty group is missing.
    fn about_to_show_group(&self, ids: Vec<i32>) -> fdo::Result<(Vec<i32>, Vec<i32>)> {
        let id_count = ids.len();
        let missing: Vec<_> = ids
            .into_iter()
            .filter(|id| self.about_to_show(*id).is_err())
            .collect();
        if id_count != 0 && missing.len() == id_count {
            Err(unknown_id())
        } else {
            Ok((Vec::new(), missing))
        }
    }

    /// Report the dbusmenu protocol version.
    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    /// Report the menu's default text direction.
    #[zbus(property)]
    fn text_direction(&self) -> &'static str {
        "ltr"
    }

    /// Report whether the menu needs attention.
    #[zbus(property)]
    fn status(&self) -> &'static str {
        self.status
    }

    /// Report the extra menu icon search paths. Token Station uses none.
    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    /// Describe the signal for updated properties and removed property names on individual rows.
    ///
    /// # Errors
    /// Returns an error if the emitter cannot send the signal.
    #[zbus(signal)]
    async fn items_properties_updated(
        emitter: &SignalEmitter<'_>,
        updated_props: Vec<(i32, Properties)>,
        removed_props: Vec<(i32, Vec<String>)>,
    ) -> zbus::Result<()>;

    /// Notify hosts of the new revision at the given parent ID.
    ///
    /// # Errors
    /// Returns an error if the emitter cannot send the signal.
    #[zbus(signal)]
    pub(super) async fn layout_updated(
        emitter: &SignalEmitter<'_>,
        revision: u32,
        parent: i32,
    ) -> zbus::Result<()>;
}
