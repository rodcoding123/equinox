use std::process::Stdio;
use tokio::process::Command;

/// Sends a lightweight native OS desktop notification (Windows Toast, macOS banner, Linux notify-send).
/// Fire-and-forget: never blocks or fails the caller if notifications are muted by the OS.
pub fn send_desktop_notification(title: &str, body: &str) {
    let t = sanitize(title);
    let b = sanitize(body);

    tokio::spawn(async move {
        if cfg!(windows) {
            let ps = format!(
                r#"[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null;
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null;
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument;
$xml.LoadXml('<toast><visual><binding template="ToastText02"><text id="1">{t}</text><text id="2">{b}</text></binding></visual></toast>');
$toast = [Windows.UI.Notifications.ToastNotification]::new($xml);
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Equinox').Show($toast);"#
            );
            let _ = Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &ps])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .await;
        } else if cfg!(target_os = "macos") {
            let script = format!("display notification \"{b}\" with title \"{t}\"");
            let _ = Command::new("osascript")
                .args(["-e", &script])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .await;
        } else {
            let _ = Command::new("notify-send")
                .args([&t, &b])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .await;
        }
    });
}

/// Opens a URL in the user's default browser cross-platform.
pub fn open_in_browser(url: &str) {
    if cfg!(windows) {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    } else if cfg!(target_os = "macos") {
        let _ = std::process::Command::new("open")
            .arg(url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    } else {
        let _ = std::process::Command::new("xdg-open")
            .arg(url)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

fn sanitize(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "")
        .replace('\'', "")
        .replace('\n', " ")
        .chars()
        .take(180)
        .collect()
}
