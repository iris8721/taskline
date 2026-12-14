use std::{
    collections::{BTreeMap, HashMap, btree_map::Entry},
    io::{self, Read, Write},
    sync::Arc,
};

pub type Catalog = BTreeMap<String, Arc<[u8]>>;
const LIMIT: usize = 2048;
const LENGTH: usize = 16 * 16 * 4;

pub fn key(path: Option<&str>, app_id: Option<&str>) -> Option<String> {
    if let Some(id) = app_id.filter(|s| !s.is_empty()) {
        return Some(format!("app:{id}"));
    }
    path.filter(|s| !s.is_empty()).map(str::to_owned)
}

pub fn for_frames(icons: &Catalog, frames: &[Arc<crate::model::Snapshot>]) -> Catalog {
    let mut paths = HashMap::new();
    let mut packages = HashMap::new();
    for (name, data) in icons {
        if let Some(id) = name.strip_prefix("app:") {
            packages.insert(id, (name, data));
        } else {
            paths.insert(name.as_str(), (name, data));
        }
    }

    let mut used = Catalog::new();
    for a in frames.iter().flat_map(|s| s.telemetry.activity.values()) {
        if used.len() == icons.len() {
            break;
        }
        if let Some((name, data)) = a.path.as_deref().and_then(|path| paths.remove(path)) {
            used.insert(name.clone(), data.clone());
        }
        if let Some((name, data)) = a.app_id.as_deref().and_then(|id| packages.remove(id)) {
            used.insert(name.clone(), data.clone());
        }
    }
    used
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid icon dictionary")
}

pub fn write(out: &mut impl Write, icons: &Catalog) -> io::Result<()> {
    if icons.len() > LIMIT {
        return Err(invalid());
    }
    out.write_all(&(icons.len() as u16).to_le_bytes())?;
    for (name, data) in icons {
        if !(1..=4096).contains(&name.len()) || name.contains('\0') || data.len() != LENGTH {
            return Err(invalid());
        }
        out.write_all(&(name.len() as u16).to_le_bytes())?;
        out.write_all(name.as_bytes())?;
        out.write_all(data)?;
    }
    Ok(())
}

pub fn read(src: &mut impl Read) -> io::Result<Catalog> {
    let mut icons = Catalog::new();
    let mut header = [0; 2];
    src.read_exact(&mut header)?;
    let count = u16::from_le_bytes(header) as usize;
    if count > LIMIT {
        return Err(invalid());
    }
    let mut buffer = [0; 4096];
    for _ in 0..count {
        src.read_exact(&mut header)?;
        let size = u16::from_le_bytes(header) as usize;
        if !(1..=buffer.len()).contains(&size) {
            return Err(invalid());
        }
        src.read_exact(&mut buffer[..size])?;
        let name = std::str::from_utf8(&buffer[..size]).map_err(|_| invalid())?;
        if name.contains('\0') {
            return Err(invalid());
        }
        let Entry::Vacant(slot) = icons.entry(name.to_owned()) else {
            return Err(invalid());
        };
        src.read_exact(&mut buffer[..LENGTH])?;
        slot.insert(Arc::from(&buffer[..LENGTH]));
    }
    Ok(icons)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn truncated_or_duplicate_images_are_rejected() {
        let mut encoded = vec![];
        write(
            &mut encoded,
            &Catalog::from([("app:example".into(), Arc::from([1; LENGTH]))]),
        )
        .unwrap();
        assert!(read(&mut &encoded[..encoded.len() - 1]).is_err());
        encoded[0] = 2;
        encoded.extend_from_within(2..);
        assert_eq!(
            read(&mut encoded.as_slice()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
