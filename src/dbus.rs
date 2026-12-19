//! The org.freedesktop.Passim D-Bus service (Linux), so an unmodified fwupd publishes to
//! ubique and downloads through it.

use crate::node::Core;
use crate::stats::Stats;
use crate::store::{PublishAttrs, StoreError};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use zbus::fdo;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::Value;

pub const NAME: &str = "org.freedesktop.Passim";

fn bus_kind() -> &'static str {
    match std::env::var("UBIQUE_DBUS_BUS").as_deref() {
        Ok("session") => "session",
        _ => "system",
    }
}

async fn connect() -> zbus::Result<zbus::Connection> {
    if bus_kind() == "session" {
        zbus::Connection::session().await
    } else {
        zbus::Connection::system().await
    }
}

/// Unique name of the current owner of org.freedesktop.Passim, if any.
pub async fn name_owner() -> Option<String> {
    let conn = connect().await.ok()?;
    let dbus = fdo::DBusProxy::new(&conn).await.ok()?;
    let n = zbus::names::BusName::try_from(NAME).ok()?;
    dbus.get_name_owner(n).await.ok().map(|o| o.to_string())
}

/// What runs behind a bus name owner: "process NAME, pid N", when the bus can tell.
pub async fn owner_process(owner: &str) -> Option<(String, u32)> {
    let conn = connect().await.ok()?;
    let dbus = fdo::DBusProxy::new(&conn).await.ok()?;
    let n = zbus::names::BusName::try_from(owner.to_string()).ok()?;
    let pid = dbus.get_connection_unix_process_id(n).await.ok()?;
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some((comm.trim().to_string(), pid))
}

/// Message for the user when another process (normally the upstream passim daemon) holds
/// the name, or None when the name is free or the bus is unavailable.
pub async fn upstream_conflict() -> Option<String> {
    let owner = name_owner().await?;
    let who = match owner_process(&owner).await {
        Some((comm, pid)) if comm.contains("passim") => {
            format!("{owner}, the upstream passim daemon (process {comm}, pid {pid})")
        }
        Some((comm, pid)) => format!(
            "{owner} (process {comm}, pid {pid}), which is most likely the upstream passim daemon"
        ),
        None => format!("{owner}, which is most likely the upstream passim daemon"),
    };
    Some(format!(
        "the D-Bus name {NAME} is already owned by {who}. \
         ubique will not fight it for the name or for port 27500. Stop passim first \
         (systemctl stop passim; systemctl disable passim)."
    ))
}

/// The `h` argument of Publish. A Publish call from fwupd carries exactly one file descriptor
/// in the message, but the number in the `h` argument is not an index into the message's
/// descriptor list (resolving it as one fails for every number but 0). So the value is read as
/// a plain integer and ignored, and the descriptor is the first one of the message, collected
/// by [`collect_fds`].
struct RawHandle;

impl zbus::zvariant::Type for RawHandle {
    const SIGNATURE: &'static zbus::zvariant::Signature = &zbus::zvariant::Signature::Fd;
}

impl<'de> serde::Deserialize<'de> for RawHandle {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        u32::deserialize(d).map(|_| RawHandle)
    }
}

type FdKey = (String, u32);

#[derive(Default)]
struct FdStash {
    map: std::sync::Mutex<HashMap<FdKey, std::os::fd::OwnedFd>>,
}

impl FdStash {
    async fn take(&self, key: &FdKey) -> Option<std::os::fd::OwnedFd> {
        for _ in 0..400 {
            if let Some(fd) = self.map.lock().unwrap().remove(key) {
                return Some(fd);
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        None
    }
}

/// Copy the first file descriptor of every incoming Publish call, keyed by sender and serial.
async fn collect_fds(conn: zbus::Connection, stash: Arc<FdStash>) {
    use futures_util::StreamExt;
    use std::os::fd::AsFd;
    let mut stream = zbus::MessageStream::from(&conn);
    while let Some(Ok(msg)) = stream.next().await {
        let h = msg.header();
        if h.message_type() != zbus::message::Type::MethodCall
            || h.member().map(|m| m.as_str()) != Some("Publish")
            || h.interface().map(|i| i.as_str()) != Some(NAME)
        {
            continue;
        }
        let Some(sender) = h.sender() else { continue };
        let key = (sender.to_string(), h.primary().serial_num().get());
        if let Some(fd) = msg.data().fds().first() {
            let raw = match fd {
                zbus::zvariant::Fd::Borrowed(b) => b.try_clone_to_owned(),
                zbus::zvariant::Fd::Owned(o) => o.as_fd().try_clone_to_owned(),
            };
            if let Ok(owned) = raw {
                let mut m = stash.map.lock().unwrap();
                if m.len() > 64 {
                    m.clear();
                }
                m.insert(key, owned);
            }
        }
    }
}

struct Passim {
    core: Arc<Core>,
    stash: Arc<FdStash>,
}

fn item_dict(i: &crate::store::ItemInfo) -> HashMap<String, Value<'static>> {
    let mut m: HashMap<String, Value<'static>> = HashMap::new();
    m.insert("hash".into(), Value::from(i.hash.clone()));
    m.insert("filename".into(), Value::from(i.filename.clone()));
    m.insert("cmdline".into(), Value::from(i.cmdline.clone()));
    m.insert("max-age".into(), Value::from(i.max_age));
    m.insert("flags".into(), Value::from(i.flags));
    m.insert("share-limit".into(), Value::from(i.share_limit));
    m.insert("size".into(), Value::from(i.size));
    m.insert("share-count".into(), Value::from(i.share_count));
    m.insert("ctime".into(), Value::from(i.ctime));
    m
}

async fn caller_uid(
    conn: &zbus::Connection,
    header: &zbus::message::Header<'_>,
) -> fdo::Result<u32> {
    let sender = header
        .sender()
        .ok_or_else(|| fdo::Error::AccessDenied("no sender".into()))?;
    let dbus = fdo::DBusProxy::new(conn).await?;
    dbus.get_connection_unix_user(zbus::names::BusName::from(sender.clone()))
        .await
}

async fn require_root(
    conn: &zbus::Connection,
    header: &zbus::message::Header<'_>,
) -> fdo::Result<()> {
    if bus_kind() == "session" {
        // development bus: the caller is the same user as the daemon
        return Ok(());
    }
    if caller_uid(conn, header).await? != 0 {
        return Err(fdo::Error::AccessDenied(
            "only root may change the shared items".into(),
        ));
    }
    Ok(())
}

#[zbus::interface(name = "org.freedesktop.Passim")]
impl Passim {
    #[zbus(property)]
    async fn daemon_version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_string()
    }

    #[zbus(property)]
    async fn uri(&self) -> String {
        format!("https://localhost:{}/", self.core.peer_port())
    }

    #[zbus(property)]
    async fn name(&self) -> String {
        self.core.instance.clone()
    }

    #[zbus(property)]
    async fn status(&self) -> u32 {
        if self.core.paused.load(Ordering::SeqCst) {
            4
        } else {
            3
        }
    }

    #[zbus(property)]
    async fn download_saving(&self) -> u64 {
        Stats::get(&self.core.stats.bytes_served)
    }

    #[zbus(property)]
    async fn carbon_saving(&self) -> f64 {
        Stats::get(&self.core.stats.bytes_served) as f64 / 1e9 * self.core.cfg.daemon.carbon_cost
    }

    async fn get_items(&self) -> Vec<HashMap<String, Value<'static>>> {
        self.core
            .store
            .list()
            .iter()
            .filter(|i| {
                i.origin == crate::store::Origin::Published
                    || i.origin == crate::store::Origin::Static
            })
            .map(item_dict)
            .collect()
    }

    async fn publish(
        &self,
        _handle: RawHandle,
        attrs: HashMap<String, zbus::zvariant::OwnedValue>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        require_root(conn, &header).await?;
        let mut a = PublishAttrs::default();
        let mut claimed_hash: Option<String> = None;
        for (k, v) in &attrs {
            match (k.as_str(), &**v) {
                ("filename", Value::Str(s)) => a.filename = Some(s.to_string()),
                ("cmdline", Value::Str(s)) => a.cmdline = Some(s.to_string()),
                ("hash", Value::Str(s)) => claimed_hash = Some(s.to_string()),
                ("max-age", Value::U32(n)) => a.max_age = Some(*n),
                ("share-limit", Value::U32(n)) => a.share_limit = Some(*n),
                ("flags", Value::U64(n)) => a.flags = *n,
                _ => {}
            }
        }
        let sender = header
            .sender()
            .ok_or_else(|| fdo::Error::InvalidArgs("no sender".into()))?;
        let key = (sender.to_string(), header.primary().serial_num().get());
        let fd = self
            .stash
            .take(&key)
            .await
            .ok_or_else(|| fdo::Error::InvalidArgs("Publish needs a file descriptor".into()))?;
        let file = tokio::fs::File::from_std(std::fs::File::from(fd));
        let meta = match self.core.store.publish_reader(file, a).await {
            Ok(m) => m,
            Err(StoreError::AlreadyExists) => {
                return Err(fdo::Error::FileExists("item already exists".into()));
            }
            Err(StoreError::TooLarge { limit }) => {
                return Err(fdo::Error::Failed(format!(
                    "item exceeds the limit of {limit} bytes"
                )));
            }
            Err(e) => return Err(fdo::Error::Failed(e.to_string())),
        };
        if let Some(h) = claimed_hash {
            if !h.is_empty() && !h.eq_ignore_ascii_case(&meta.hash) {
                let _ = self.core.store.unpublish(&meta.hash);
                return Err(fdo::Error::InvalidArgs(format!(
                    "content hashes to {} not {h}",
                    meta.hash
                )));
            }
        }
        self.core.discovery.clear_nobody(&meta.hash);
        self.core.changed();
        let _ = Passim::changed(&emitter).await;
        Ok(())
    }

    async fn unpublish(
        &self,
        hash: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] conn: &zbus::Connection,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> fdo::Result<()> {
        require_root(conn, &header).await?;
        match self.core.store.unpublish(&hash.to_ascii_lowercase()) {
            Ok(()) => {
                self.core.changed();
                let _ = Passim::changed(&emitter).await;
                Ok(())
            }
            Err(_) => Err(fdo::Error::FileNotFound(format!("no item {hash}"))),
        }
    }

    #[zbus(signal)]
    async fn changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// Claim the name and serve until the connection drops. Returns an error message when the
/// service cannot be provided; the rest of the daemon keeps running.
pub async fn serve(core: Arc<Core>) -> Result<(), String> {
    let conn = connect()
        .await
        .map_err(|e| format!("no D-Bus {} bus: {e}", bus_kind()))?;
    let stash = Arc::new(FdStash::default());
    tokio::spawn(collect_fds(conn.clone(), stash.clone()));
    conn.object_server()
        .at(
            "/",
            Passim {
                core: core.clone(),
                stash,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    let n = zbus::names::WellKnownName::try_from(NAME).map_err(|e| e.to_string())?;
    let reply = conn
        .request_name_with_flags(n, zbus::fdo::RequestNameFlags::DoNotQueue.into())
        .await
        .map_err(|e| {
            format!("cannot claim {NAME}: {e} (is the policy file installed? ubique setup fwupd)")
        })?;
    use zbus::fdo::RequestNameReply::*;
    match reply {
        PrimaryOwner | AlreadyOwner => {}
        Exists | InQueue => {
            return Err(upstream_conflict()
                .await
                .unwrap_or_else(|| format!("{NAME} is owned by another process")));
        }
    }
    crate::info!("D-Bus: serving {NAME} on the {} bus", bus_kind());
    // forward changes as the Changed signal
    let mut rx = core.changed_tx.subscribe();
    loop {
        match rx.recv().await {
            Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                if let Ok(iface) = conn.object_server().interface::<_, Passim>("/").await {
                    let _ = Passim::changed(iface.signal_emitter()).await;
                }
            }
            Err(_) => return Ok(()),
        }
    }
}
