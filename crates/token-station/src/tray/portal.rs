//! The desktop colour scheme, read from the freedesktop appearance portal.
//!
//! `org.freedesktop.portal.Settings.Read("org.freedesktop.appearance", "color-scheme")`
//! answers `0` (no preference), `1` (prefer dark) or `2` (prefer light). Portals of
//! different vintages wrap the answer in one or two variants, so the parsing walks
//! through them. A missing portal is not an error: the tray keeps the documented
//! default of dark bars on a light panel.

use zbus::Variant;

use crate::tray::palette::ColorScheme;

/// Namespace the appearance settings live in.
pub const APPEARANCE: &str = "org.freedesktop.appearance";
/// Key holding the light/dark preference.
pub const COLOR_SCHEME: &str = "color-scheme";

/// Client side of the settings portal.
#[zbus::proxy(
    interface = "org.freedesktop.portal.Settings",
    default_service = "org.freedesktop.portal.Desktop",
    default_path = "/org/freedesktop/portal/desktop"
)]
pub trait Settings {
    /// Read the variant for a setting identified by namespace and key.
    ///
    /// # Errors
    /// Returns a D-Bus error if the setting cannot be read.
    fn read(&self, namespace: &str, key: &str) -> zbus::Result<zbus::OwnedVariant>;

    /// Receive changes with the setting namespace, key, and new variant value.
    #[zbus(signal)]
    fn setting_changed(
        &self,
        namespace: String,
        key: String,
        value: zbus::OwnedVariant,
    ) -> zbus::Result<()>;
}

/// Read the color scheme from a portal value, including nested variants.
/// Returns `None` for unsupported types or integers outside the `u32` range.
pub fn scheme_from_value(value: &Variant<'_>) -> Option<ColorScheme> {
    match value {
        Variant::U32(number) => Some(ColorScheme::from_portal(*number)),
        Variant::U8(number) => Some(ColorScheme::from_portal(u32::from(*number))),
        Variant::I32(number) => u32::try_from(*number).ok().map(ColorScheme::from_portal),
        Variant::U64(number) => u32::try_from(*number).ok().map(ColorScheme::from_portal),
        Variant::Variant(inner) => scheme_from_value(inner),
        _ => None,
    }
}

/// Ask the portal once; `None` when it is absent or answers something unreadable.
pub async fn read_scheme(connection: &zbus::Connection) -> Option<ColorScheme> {
    let proxy = SettingsProxy::new(connection).await.ok()?;
    let value = proxy.read(APPEARANCE, COLOR_SCHEME).await.ok()?;
    scheme_from_value(&value)
}

/// Is this `SettingChanged` about the colour scheme?
#[must_use]
pub fn is_color_scheme(namespace: &str, key: &str) -> bool {
    namespace == APPEARANCE && key == COLOR_SCHEME
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse the standard portal color-scheme values.
    #[test]
    fn a_bare_number_is_read_directly() {
        assert_eq!(
            scheme_from_value(&Variant::U32(1)),
            Some(ColorScheme::Dark),
            "1 means prefer-dark"
        );
        assert_eq!(
            scheme_from_value(&Variant::U32(2)),
            Some(ColorScheme::Light)
        );
        assert_eq!(
            scheme_from_value(&Variant::U32(0)),
            Some(ColorScheme::Light)
        );
    }

    /// Parse values from portals that wrap the scheme more than once.
    #[test]
    fn nested_variants_are_unwrapped() {
        let once = Variant::Variant(Box::new(Variant::U32(1)));
        assert_eq!(scheme_from_value(&once), Some(ColorScheme::Dark));
        let twice = Variant::Variant(Box::new(Variant::Variant(Box::new(Variant::U32(2)))));
        assert_eq!(scheme_from_value(&twice), Some(ColorScheme::Light));
    }

    /// Accept nonnegative schemes encoded with other integer widths.
    #[test]
    fn other_integer_widths_still_parse() {
        assert_eq!(scheme_from_value(&Variant::U8(1)), Some(ColorScheme::Dark));
        assert_eq!(scheme_from_value(&Variant::I32(1)), Some(ColorScheme::Dark));
        assert_eq!(scheme_from_value(&Variant::U64(1)), Some(ColorScheme::Dark));
        assert_eq!(scheme_from_value(&Variant::I32(-1)), None);
    }

    /// Reject values with a signature that cannot represent a scheme.
    #[test]
    fn nonsense_is_rejected_rather_than_guessed() {
        assert_eq!(scheme_from_value(&Variant::Str("dark".into())), None);
        assert_eq!(scheme_from_value(&Variant::Bool(true)), None);
    }

    #[test]
    fn only_the_colour_scheme_key_matters() {
        assert!(is_color_scheme(APPEARANCE, COLOR_SCHEME));
        assert!(!is_color_scheme(APPEARANCE, "accent-color"));
        assert!(!is_color_scheme(
            "org.gnome.desktop.interface",
            COLOR_SCHEME
        ));
    }
}
