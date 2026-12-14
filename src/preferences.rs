use crate::{
    draw::Scale,
    report::Order,
    shell::{COL, Menu},
    view::{Tab, View},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::PathBuf,
};
use windows_sys::Win32::{
    Foundation::HWND,
    UI::{Controls::*, WindowsAndMessaging::*},
};

const MAX_PREFERENCES_BYTES: u64 = 1024 * 1024;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Layout {
    widths: Vec<i32>,
    order: Vec<i32>,
    sort: Option<(usize, bool)>,
}
impl Layout {
    fn split_gpu_memory(&mut self) {
        const OLD_GPU: usize = 8;
        let old_count = self.widths.len();
        if !matches!(old_count, 17 | 18) || !self.valid(old_count) {
            return;
        }
        if old_count == 17 {
            self.order.push(17);
            self.widths.push(-145);
        }
        let sign = self.widths[OLD_GPU].signum();
        self.widths[OLD_GPU] = sign * self.widths[OLD_GPU].abs().max(118);
        self.widths.insert(OLD_GPU + 1, sign * 111);
        let mut insert_at = 0;
        for (position, column) in self.order.iter_mut().enumerate() {
            if *column == OLD_GPU as i32 {
                insert_at = position + 1;
            } else if *column > OLD_GPU as i32 {
                *column += 1;
            }
        }
        self.order.insert(insert_at, (OLD_GPU + 1) as i32);
        if let Some((column, _)) = &mut self.sort {
            if *column >= old_count {
                self.sort = None;
            } else if *column > OLD_GPU {
                *column += 1;
            }
        }
    }

    fn valid(&self, count: usize) -> bool {
        self.widths.len() == count
            && self.order.len() == count
            && self.widths.first().is_some_and(|&n| n > 0)
            && self
                .widths
                .iter()
                .all(|v| (1..=5000).contains(&v.unsigned_abs()))
            && (0..count as i32).all(|column| self.order.contains(&column))
    }

    fn apply_sort(&self, v: &mut View) {
        if let Some((column, ascending)) = self.sort
            && column < self.widths.len()
        {
            v.page_mut().order = Some(Order { column, ascending });
        }
    }
}

fn read_speed<'de, D: serde::Deserializer<'de>>(de: D) -> Result<usize, D::Error> {
    let speed = serde_json::Number::deserialize(de)?;
    Ok(speed.as_u64().filter(|&n| n <= 3).unwrap_or(0) as usize)
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    #[serde(
        alias = "grouped",
        deserialize_with = "crate::process_table::read_mode"
    )]
    pub mode: crate::process_table::Mode,
    pub highlighting: crate::highlight::Highlighting,
    #[serde(deserialize_with = "read_speed")]
    pub speed: usize,
    pub timeline: bool,
    pages: BTreeMap<String, Layout>,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            mode: crate::process_table::Mode::Tree,
            highlighting: Default::default(),
            speed: 0,
            timeline: false,
            pages: BTreeMap::new(),
        }
    }
}
fn path() -> io::Result<PathBuf> {
    let dir = std::env::var_os("LOCALAPPDATA")
        .ok_or_else(|| io::Error::other("Local application folder unavailable"))?;
    Ok(PathBuf::from(dir).join("Taskline").join("view.json"))
}
impl Preferences {
    pub fn load() -> Self {
        path()
            .and_then(File::open)
            .and_then(Self::read)
            .unwrap_or_default()
    }

    fn read(src: impl Read) -> io::Result<Self> {
        let mut src = src.take(MAX_PREFERENCES_BYTES + 1);
        let mut p: Self = serde_json::from_reader(BufReader::new(&mut src))?;
        if src.limit() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Preferences too large",
            ));
        }
        if let Some(layout) = p.pages.get_mut(Tab::Processes.text()) {
            layout.split_gpu_memory();
        }
        p.highlighting.normalize();
        Ok(p)
    }

    pub fn save(&self) -> io::Result<()> {
        let file = path()?;
        fs::create_dir_all(file.parent().unwrap())?;
        crate::recording::write_atomic(&file, |file| {
            let mut out = BufWriter::new(file);
            serde_json::to_writer(&mut out, self)?;
            out.flush()
        })
    }

    pub fn capture(&mut self, list: HWND, v: &View, scale: Scale) {
        if v.tab == Tab::Performance {
            return;
        }
        let count = v.report.columns.len();
        let mut order = vec![0i32; count];
        let mut widths = Vec::with_capacity(count);
        let old = self.pages.get(v.tab.text());
        // SAFETY: the list owns exactly count columns and the output array has count entries.
        unsafe {
            if SendMessageW(
                list,
                LVM_GETCOLUMNORDERARRAY,
                count,
                order.as_mut_ptr() as isize,
            ) == 0
            {
                return;
            }
            for (i, col) in v.report.columns.iter().enumerate() {
                let width = SendMessageW(list, LVM_GETCOLUMNWIDTH, i, 0) as i32;
                let previous = old
                    .and_then(|l| l.widths.get(i))
                    .copied()
                    .unwrap_or(col.width)
                    .unsigned_abs()
                    .min(5000) as i32;
                widths.push(if width <= 0 && i > 0 {
                    -previous.max(32)
                } else {
                    scale.units(width).clamp(32, 5000)
                });
            }
        }
        let sort = v.order();
        self.pages.insert(
            v.tab.text().to_owned(),
            Layout {
                widths,
                order,
                sort: Some((sort.column, sort.ascending)),
            },
        );
    }
    // The process tree sorts its siblings while building the report.
    pub fn restore_sort(&self, v: &mut View) {
        if v.tab == Tab::Processes
            && let Some(layout) = self.pages.get(v.tab.text())
            && layout.valid(crate::process_table::COLUMNS.len())
        {
            layout.apply_sort(v);
        }
    }

    pub fn restore(&self, v: &mut View) -> (Vec<i32>, Vec<i32>) {
        let count = v.report.columns.len();
        if let Some(data) = self.pages.get(v.tab.text()).filter(|l| l.valid(count)) {
            if v.tab != Tab::Processes {
                data.apply_sort(v);
            }
            return (
                data.widths.iter().map(|n| (*n).max(0)).collect(),
                data.order.clone(),
            );
        }
        let mut widths: Vec<_> = v.report.columns.iter().map(|col| col.width).collect();
        if v.tab == Tab::Processes {
            for width in widths.iter_mut().skip(10) {
                *width = 0;
            }
        }
        if v.tab == Tab::Apps
            && let Some(last) = widths.last_mut()
        {
            *last = 0;
        }
        (widths, vec![])
    }
    pub fn menu(&self, v: &View) -> Menu {
        let m = Menu::popup();
        let layout = self.pages.get(v.tab.text());
        for (i, col) in v.report.columns.iter().enumerate() {
            let on = layout.and_then(|l| l.widths.get(i)).is_none_or(|n| *n > 0);
            m.add(COL + i as u32, col.name, on, i > 0);
        }
        m.separator();
        m.item(COL + 99, "Restore default columns");
        m
    }
    pub fn toggle(&mut self, list: HWND, v: &View, scale: Scale, i: usize) {
        self.capture(list, v, scale);
        if i == 99 {
            self.pages.remove(v.tab.text());
        } else if i != 0
            && let Some(n) = self
                .pages
                .get_mut(v.tab.text())
                .and_then(|l| l.widths.get_mut(i))
        {
            *n = -*n;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_process_sort_is_ready_before_the_first_report() {
        let json = serde_json::json!({
            "grouped": false,
            "speed": 4,
            "highlighting": {"duration_ms": 45000, "rules": []},
            "pages": {"Processes": {
                "widths": vec![80; 17],
                "order": (0..17).collect::<Vec<_>>(),
                "sort": [16, true],
            }}
        });
        let prefs = Preferences::read(json.to_string().as_bytes()).unwrap();
        assert_eq!(prefs.mode, crate::process_table::Mode::Flat);
        assert_eq!(prefs.speed, 0);
        assert_eq!(prefs.highlighting.duration_ms, 30_000);
        let mut view = View::default();
        prefs.restore_sort(&mut view);
        assert_eq!(view.order().column, 17);
        assert!(view.order().ascending);
        assert!(prefs.pages["Processes"].widths[18] < 0);
    }

    #[test]
    fn negative_speed_does_not_discard_other_preferences() {
        let prefs = Preferences::read(br#"{"speed":-1,"timeline":true}"#.as_slice()).unwrap();
        assert_eq!(prefs.speed, 0);
        assert!(prefs.timeline);
    }

    #[test]
    fn migration_does_not_turn_an_invalid_sort_into_a_new_column() {
        for count in [17, 18] {
            let mut layout = Layout {
                widths: vec![80; count],
                order: (0..count as i32).collect(),
                sort: Some((count, true)),
            };
            layout.split_gpu_memory();
            assert!(layout.valid(19));
            assert_eq!(layout.sort, None);
        }
    }

    #[test]
    fn splitting_gpu_columns_preserves_hidden_state_reordering_and_sort_target() {
        let mut layout = Layout {
            widths: vec![80; 18],
            order: (0..18).collect(),
            sort: Some((10, false)),
        };
        layout.widths[8] = -106;
        layout.order.swap(2, 8);
        layout.split_gpu_memory();
        assert!(layout.valid(19));
        assert_eq!(&layout.order[2..4], &[8, 9]);
        assert!(layout.widths[8] < 0 && layout.widths[9] < 0);
        assert_eq!(layout.sort, Some((11, false)));
        layout.split_gpu_memory();
        assert_eq!(layout.widths.len(), 19);
    }

    #[test]
    fn corrupt_order_or_invisible_primary_never_reaches_the_control() {
        let mut l = Layout {
            widths: vec![100, -90],
            order: vec![1, 0],
            sort: None,
        };
        assert!(l.valid(2));
        l.order = vec![1, 1];
        assert!(!l.valid(2));
        l.order = vec![0, 1];
        l.widths[0] = 0;
        assert!(!l.valid(2));
    }
}
