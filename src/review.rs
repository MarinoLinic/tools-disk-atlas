use crate::{Index, display_windows_path};
use serde::Serialize;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    InstalledApps,
    AppData,
    Review,
    Other,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "Keep / System",
            Self::InstalledApps => "Installed apps",
            Self::AppData => "App data",
            Self::Review => "Review contents",
            Self::Other => "Other files",
        }
    }

    pub fn guidance(self) -> &'static str {
        match self {
            Self::System => {
                "Keep this Windows-managed storage in place. Use supported Windows settings or servicing tools if you need to change its footprint."
            }
            Self::InstalledApps => {
                "Check whether you still use the installed apps. Use their supported uninstallers if you decide to remove them."
            }
            Self::AppData => {
                "Identify the application and check which files are live data, settings, or caches. Use the application's own cleanup controls where available."
            }
            Self::Review => {
                "Inspect the contents and verify that you have a usable copy before archiving any files. Folder size describes usage."
            }
            Self::Other => {
                "This is the parent allocation left after accounting for visible children. It can include files and folders omitted from a saved index."
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Folder(usize),
    File(usize),
    Other,
}

impl Serialize for Kind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Folder(_) => "folder",
            Self::File(_) => "file",
            Self::Other => "other",
        })
    }
}

#[derive(Clone, Serialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub role: Role,
    pub kind: Kind,
    pub allocated: Option<u64>,
    pub logical: Option<u64>,
    pub coverage_notices: u64,
    pub guidance: &'static str,
}

fn drive_part(path: &str) -> Option<&str> {
    if path.as_bytes().get(1) != Some(&b':') {
        return None;
    }
    path.get(2..)?
        .trim_start_matches(['/', '\\'])
        .split(['/', '\\'])
        .next()
}

pub fn is_windows_system_file(path: &str) -> bool {
    let path = display_windows_path(path);
    let Some(part) = drive_part(&path) else {
        return false;
    };
    !path.get(3..).unwrap_or_default().contains(['/', '\\'])
        && ["pagefile.sys", "swapfile.sys", "hiberfil.sys"]
            .iter()
            .any(|name| name.eq_ignore_ascii_case(part))
}

pub fn role(path: &str) -> Role {
    let path = display_windows_path(path);
    if let Some(part) = drive_part(&path) {
        let part = part.to_ascii_lowercase();
        return match part.as_str() {
            "windows"
            | "system volume information"
            | "recovery"
            | "pagefile.sys"
            | "swapfile.sys"
            | "hiberfil.sys" => Role::System,
            "program files" | "program files (x86)" => Role::InstalledApps,
            "programdata" => Role::AppData,
            _ if part.starts_with('$') => Role::System,
            _ => Role::Review,
        };
    }
    Role::Review
}

pub fn name(path: &str) -> &str {
    let raw = path.trim_end_matches(['/', '\\']);
    if raw.is_empty() || raw.ends_with(':') {
        path
    } else {
        raw.rsplit(['/', '\\']).next().unwrap_or(path)
    }
}

pub fn folder(index: &Index, id: usize) -> Entry {
    let item = &index.snapshot.folders[id];
    let role = role(&item.path);
    Entry {
        name: name(&item.path).into(),
        path: item.path.clone(),
        role,
        kind: Kind::Folder(id),
        allocated: (item.allocated > 0 || item.errors == 0).then_some(item.allocated),
        logical: Some(item.logical),
        coverage_notices: item.errors,
        guidance: role.guidance(),
    }
}

pub fn file(index: &Index, id: usize) -> Entry {
    let item = &index.snapshot.large_files[id];
    let role = role(&item.path);
    Entry {
        name: name(&item.path).into(),
        path: item.path.clone(),
        role,
        kind: Kind::File(id),
        allocated: item.allocation_known.then_some(item.allocated),
        logical: Some(item.logical),
        coverage_notices: u64::from(!item.allocation_known),
        guidance: role.guidance(),
    }
}

pub fn entries(index: &Index, id: usize) -> Vec<Entry> {
    let mut items: Vec<_> = index
        .children(id)
        .iter()
        .map(|&id| folder(index, id))
        .chain(index.known_files(id).iter().map(|&id| file(index, id)))
        .collect();
    items.sort_by(|a, b| b.allocated.cmp(&a.allocated).then(a.name.cmp(&b.name)));

    let visible = items
        .iter()
        .filter_map(|item| item.allocated)
        .fold(0, u64::saturating_add);
    let parent = &index.snapshot.folders[id];
    let remain = parent.allocated.saturating_sub(visible);
    if remain > 0 {
        let role = if role(&parent.path) == Role::System {
            Role::System
        } else {
            Role::Other
        };
        items.push(Entry {
            name: "Other files".into(),
            path: parent.path.clone(),
            kind: Kind::Other,
            role,
            allocated: Some(remain),
            logical: None,
            coverage_notices: 0,
            guidance: Role::Other.guidance(),
        });
    }
    items
}
