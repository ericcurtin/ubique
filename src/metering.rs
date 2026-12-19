//! Metered connection detection.
//!
//! Linux: NetworkManager's `Metered` property over the system bus. Other platforms have no
//! detection; `ubique pause` is the manual switch there.

#[cfg(target_os = "linux")]
pub async fn is_metered() -> Option<bool> {
    let conn = zbus::Connection::system().await.ok()?;
    let proxy = zbus::Proxy::new(
        &conn,
        "org.freedesktop.NetworkManager",
        "/org/freedesktop/NetworkManager",
        "org.freedesktop.NetworkManager",
    )
    .await
    .ok()?;
    let v: u32 = proxy.get_property("Metered").await.ok()?;
    // 0 unknown, 1 yes, 2 no, 3 guess yes, 4 guess no
    Some(v == 1 || v == 3)
}

#[cfg(not(target_os = "linux"))]
pub async fn is_metered() -> Option<bool> {
    None
}

/// Whether this platform can detect metered connections at all.
pub fn supported() -> bool {
    cfg!(target_os = "linux")
}
