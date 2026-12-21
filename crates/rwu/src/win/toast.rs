//! Desktop notifications.

use std::path::Path;

use anyhow::Result;
use serde_json::json;
use windows::{
    Data::Xml::Dom::XmlDocument,
    UI::Notifications::{ToastNotification, ToastNotificationManager},
    Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW},
    core::{HSTRING, h},
};

use crate::{config::NotificationConfig, logger::Logger, types::Notifier};

const APP_ID: &str = "Raphiiko.RaphiiWinUtils";

pub struct Toaster {
    enabled: bool,
    log: Logger,
}

impl Toaster {
    pub fn new(config: NotificationConfig, log: &Logger) -> Self {
        Self {
            enabled: config.enabled,
            log: log.child("notify"),
        }
    }
}

impl Notifier for Toaster {
    fn send(&self, title: &str, body: &str) {
        if !self.enabled {
            return;
        }
        if let Err(error) = show(title, body) {
            self.log.warn(
                "Failed to send notification",
                json!({"error": error.to_string()}),
            );
        }
    }
}

fn show(title: &str, body: &str) -> Result<()> {
    let toast = ToastNotification::CreateToastNotification(&toast_xml(title, body)?)?;
    ToastNotificationManager::CreateToastNotifierWithId(&APP_ID.into())?.Show(&toast)?;
    Ok(())
}

fn toast_xml(title: &str, body: &str) -> Result<XmlDocument> {
    let xml = XmlDocument::new()?;
    xml.LoadXml(h!(
        r#"<toast><visual><binding template="ToastGeneric"><text/><text/></binding></visual><audio silent="true"/></toast>"#
    ))?;
    let texts = xml.GetElementsByTagName(h!("text"))?;
    texts.Item(0)?.SetInnerText(&title.into())?;
    texts.Item(1)?.SetInnerText(&body.into())?;
    Ok(xml)
}

/// Tells Windows the name and icon of the app that sends the notifications. Without it, Windows
/// drops them.
pub fn register_app(app_name: &str, icon: &Path) -> Result<()> {
    register(APP_ID, app_name, icon)
}

fn register(app_id: &str, app_name: &str, icon: &Path) -> Result<()> {
    let key = HSTRING::from(format!(r"Software\Classes\AppUserModelId\{app_id}"));
    for (name, value) in [
        (h!("DisplayName"), HSTRING::from(app_name)),
        (h!("IconUri"), HSTRING::from(icon)),
    ] {
        // The size includes the terminating zero, which HSTRING has after its characters.
        let size = (value.len() as u32 + 1) * 2;
        let data = Some(value.as_ptr().cast());
        unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &key, name, REG_SZ.0, data, size) }.ok()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Registry::RegDeleteTreeW;

    use super::*;

    #[test]
    fn escapes_the_texts() {
        let xml = toast_xml("A & B", "<b>").unwrap().GetXml().unwrap();
        let xml = xml.to_string_lossy();
        assert!(
            xml.contains("<text>A &amp; B</text><text>&lt;b&gt;</text>"),
            "{xml}"
        );
    }

    fn delivered(app_id: &str) -> u32 {
        let history = ToastNotificationManager::History().unwrap();
        history
            .GetHistoryWithId(&app_id.into())
            .unwrap()
            .Size()
            .unwrap()
    }

    #[test]
    #[ignore = "registers a temporary app, without a popup"]
    fn windows_delivers_toasts_of_a_registered_app() {
        let id = format!("Raphiiko.Test-{}", uuid::Uuid::new_v4());
        register(&id, "RaphiiWinUtils test", Path::new(r"C:\icon.png")).unwrap();
        let toast = ToastNotification::CreateToastNotification(&toast_xml("Test", "Test").unwrap())
            .unwrap();
        toast.SetSuppressPopup(true).unwrap();
        let shown = ToastNotificationManager::CreateToastNotifierWithId(&id.as_str().into())
            .and_then(|notifier| notifier.Show(&toast));
        std::thread::sleep(std::time::Duration::from_secs(1));
        let count = delivered(&id);
        let history = ToastNotificationManager::History().unwrap();
        let _ = history.ClearWithId(&id.as_str().into());
        for parent in [
            r"Software\Classes\AppUserModelId",
            r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings",
        ] {
            let key = HSTRING::from(format!(r"{parent}\{id}"));
            let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &key) };
        }
        shown.unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    #[ignore = "shows a notification"]
    fn shows_a_toast() {
        let before = delivered(APP_ID);
        show("RaphiiWinUtils", "Notification test").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        assert!(delivered(APP_ID) > before);
    }
}
