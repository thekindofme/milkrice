//! Calendars from Evolution Data Server, the service behind GNOME Calendar, Evolution and GNOME's
//! Online Accounts (Google, Microsoft, Nextcloud, local). It is asked over the session bus and
//! answers with iCalendar text, which `ics` already knows how to expand.
//!
//! Any program may read these calendars, so Milkrice keeps its own permission: nothing is read
//! until the user allows it, and `revoke_access` takes that back.
use super::CalendarAuth;
use crate::types::CalEvent;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use zbus::blocking::{connection, fdo::DBusProxy, Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const BUS: &str = "org.gnome.evolution.dataserver";
const TIMEOUT: Duration = Duration::from_secs(15);

fn consent_file() -> PathBuf {
    crate::paths::data_dir().join("calendar-allowed")
}

fn connect() -> Result<Connection> {
    Ok(connection::Builder::session()?.method_timeout(TIMEOUT).build()?)
}

/// The service's bus names end in an interface version that changes between releases
/// (`…Calendar8`), so look up the installed one.
fn service(bus: &Connection, kind: &str) -> Result<String> {
    let prefix = format!("{BUS}.{kind}");
    let dbus = DBusProxy::new(bus)?;
    let version = |name: &str| name.strip_prefix(&prefix)?.parse::<u32>().ok();
    let names = dbus.list_activatable_names()?.into_iter().chain(dbus.list_names()?);
    let (_, name) = names.filter_map(|n| Some((version(n.as_str())?, n))).max_by_key(|(v, _)| *v).context("no calendar service on this computer")?;
    Ok(name.to_string())
}

pub fn auth_status() -> CalendarAuth {
    match connect().and_then(|bus| service(&bus, "Calendar")) {
        Err(_) => CalendarAuth::Unsupported,
        Ok(_) if consent_file().exists() => CalendarAuth::Authorized,
        Ok(_) => CalendarAuth::NotDetermined,
    }
}

pub fn request_access() -> Result<bool> {
    std::fs::write(consent_file(), "").context("saving the calendar permission")?;
    Ok(auth_status() == CalendarAuth::Authorized)
}

pub fn revoke_access() -> Result<()> {
    match std::fs::remove_file(consent_file()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).context("removing the calendar permission"),
        _ => Ok(()),
    }
}

/// One entry of the service's registry: an account or a calendar in it.
#[derive(Debug, Default, PartialEq)]
struct Source {
    name: String,
    enabled: bool,
    parent: Option<String>,
    is_calendar: bool,
    /// Ticked in the calendar app's list.
    selected: bool,
    color: Option<String>,
}

/// Sources are described in key-file text: `[Group]` headings with `Key=value` lines.
fn parse_source(text: &str) -> Source {
    let mut s = Source { enabled: true, selected: true, ..Default::default() };
    let mut group = "";
    for line in text.lines().map(str::trim) {
        if let Some(g) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            group = g;
            s.is_calendar |= g == "Calendar";
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        match (group, key) {
            ("Data Source", "DisplayName") => s.name = value.to_string(),
            ("Data Source", "Enabled") => s.enabled = value != "false",
            ("Data Source", "Parent") => s.parent = Some(value.to_string()).filter(|v| !v.is_empty()),
            ("Calendar", "Selected") => s.selected = value != "false",
            ("Calendar", "Color") => s.color = Some(value.to_string()).filter(|v| v.starts_with('#')),
            _ => {}
        }
    }
    s
}

/// A calendar counts when it is ticked and neither it nor the account it belongs to is off.
fn is_shown(uid: &str, all: &HashMap<String, Source>) -> bool {
    let Some(cal) = all.get(uid) else { return false };
    // Bounded in case two sources name each other as parent.
    let mut chain = std::iter::successors(Some(cal), |s| all.get(s.parent.as_ref()?)).take(8);
    cal.is_calendar && cal.selected && chain.all(|s| s.enabled)
}

type Interfaces = HashMap<String, HashMap<String, OwnedValue>>;

fn sources(bus: &Connection) -> Result<HashMap<String, Source>> {
    let manager = Proxy::new(bus, service(bus, "Sources")?, "/org/gnome/evolution/dataserver/SourceManager", "org.freedesktop.DBus.ObjectManager")?;
    let objects: HashMap<OwnedObjectPath, Interfaces> = manager.call("GetManagedObjects", &())?;
    let text = |props: &HashMap<String, OwnedValue>, key: &str| props.get(key).and_then(|v| <&str>::try_from(v).ok()).map(str::to_string);
    Ok(objects
        .values()
        .filter_map(|o| o.get(&format!("{BUS}.Source")))
        .filter_map(|p| Some((text(p, "UID")?, parse_source(&text(p, "Data")?))))
        .collect())
}

fn read_calendar(bus: &Connection, factory: &Proxy, uid: &str, source: &Source, start: DateTime<Utc>, end: DateTime<Utc>) -> Result<Vec<CalEvent>> {
    let (path, owner): (String, String) = factory.call("OpenCalendar", &(uid))?;
    let cal = Proxy::new(bus, owner, path, format!("{BUS}.Calendar"))?;
    cal.call::<_, _, Vec<String>>("Open", &())?;
    // Whose calendar it is tells which invitations were declined. Local ones have no address.
    let owner_email = cal.get_property::<String>("CalEmailAddress").ok().filter(|e| e.contains('@'));
    let at = |t: DateTime<Utc>| t.format("%Y%m%dT%H%M%SZ").to_string();
    let query = format!("(occur-in-time-range? (make-time \"{}\") (make-time \"{}\"))", at(start), at(end));
    let objects: Vec<String> = cal.call("GetObjectList", &(query))?;
    let mut events = crate::ics::parse(&objects.join("\n"), &source.name, owner_email.as_deref(), start, end);
    for e in events.iter_mut() {
        e.calendar_color = source.color.clone();
    }
    Ok(events)
}

pub fn events_between(start: DateTime<Utc>, end: DateTime<Utc>) -> Result<Vec<CalEvent>> {
    anyhow::ensure!(auth_status() == CalendarAuth::Authorized, "calendar access not authorized");
    let bus = connect()?;
    let all = sources(&bus).context("listing calendars")?;
    let factory = Proxy::new(&bus, service(&bus, "Calendar")?, "/org/gnome/evolution/dataserver/CalendarFactory", format!("{BUS}.CalendarFactory"))?;
    let mut out = Vec::new();
    for (uid, source) in all.iter().filter(|(uid, _)| is_shown(uid, &all)) {
        // One account that is offline or signed out must not hide the others.
        match read_calendar(&bus, &factory, uid, source, start, end) {
            Ok(events) => out.extend(events),
            Err(e) => log::warn!("calendar '{}' couldn't be read: {e:#}", source.name),
        }
    }
    out.sort_by_key(|e| (e.start, e.end));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_calendar_source() {
        let s = parse_source("\n[Data Source]\nDisplayName=Work\nDisplayName[fr]=Travail\nEnabled=true\nParent=google-1\n\n[Calendar]\nBackendName=caldav\nColor=#3584e4\nSelected=true\n");
        assert_eq!(s, Source { name: "Work".into(), enabled: true, parent: Some("google-1".into()), is_calendar: true, selected: true, color: Some("#3584e4".into()) });
        assert!(!parse_source("[Data Source]\nDisplayName=Contacts\n[Address Book]\nBackendName=local\n").is_calendar);
    }

    #[test]
    fn hidden_calendars_and_switched_off_accounts_are_left_out() {
        let cal = |parent: &str, extra: &str| parse_source(&format!("[Data Source]\nParent={parent}\n[Calendar]\n{extra}"));
        let all = HashMap::from([
            ("on".to_string(), parse_source("[Data Source]\nEnabled=true\n[Collection]\n")),
            ("off".to_string(), parse_source("[Data Source]\nEnabled=false\n[Collection]\n")),
            ("shown".to_string(), cal("on", "")),
            ("unticked".to_string(), cal("on", "Selected=false")),
            ("of-off-account".to_string(), cal("off", "")),
        ]);
        let shown: Vec<&str> = all.keys().map(String::as_str).filter(|u| is_shown(u, &all)).collect();
        assert_eq!(shown, ["shown"]);
    }
}
