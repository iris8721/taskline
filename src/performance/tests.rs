use super::*;
use crate::{telemetry::Telemetry, view::Tab};
use std::sync::Arc;

fn frame(at_ms: u64, ids: impl IntoIterator<Item = u64>) -> Arc<Snapshot> {
    let adapters = ids
        .into_iter()
        .enumerate()
        .map(|(i, id)| Adapter {
            id,
            rx_bps: Some(i as u64),
            ..Default::default()
        })
        .collect();
    Arc::new(Snapshot {
        at_ms,
        clock_ms: at_ms,
        cpu: Some(15.),
        cores: vec![15.; 256],
        memory_used: 8,
        memory_total: 16,
        processes: vec![],
        telemetry: Telemetry {
            adapters,
            ..Default::default()
        },
    })
}

fn view() -> View {
    View {
        w: 880,
        h: 510,
        tab: Tab::Performance,
        timeline: true,
        ..Default::default()
    }
}

#[test]
fn review_follows_interface_identity_not_enumeration_or_live_data() {
    let mut v = view();
    v.history.push(frame(0, [88]));
    v.history.open(
        vec![frame(0, [9]), frame(500, [9, 7]), frame(1000, [7, 9])],
        "test".into(),
    );
    let mut page = Performance::default();
    page.navigate(&v, 2);
    assert_eq!(network(page.layout(&v).unwrap().s, 7), [Some(0), None]);
    v.history.seek(1);
    let l = page.layout(&v).unwrap();
    assert_eq!(l.index, 3);
    assert_eq!(l.device.key(), Key::Net(7));
    assert_eq!(network(l.s, 7), [Some(1), None]);
    v.history.seek(0);
    let l = page.layout(&v).unwrap();
    assert_eq!(network(l.s, 7), [None; 2]);
    assert_eq!(l.device.key(), Key::Cpu);
    v.history.seek(2);
    assert_eq!(page.layout(&v).unwrap().device.key(), Key::Net(7));
    v.live();
    assert_eq!(page.layout(&v).unwrap().device.key(), Key::Cpu);
}

#[test]
fn disconnected_interfaces_do_not_bury_gpus_or_connected_interfaces() {
    let mut v = view();
    let mut sample = frame(0, 10..24);
    let t = &mut Arc::get_mut(&mut sample).unwrap().telemetry;
    t.disks = (0..4)
        .map(|id| Disk {
            id,
            ..Default::default()
        })
        .collect();
    t.gpus = (1..=2)
        .map(|id| Gpu {
            id,
            ..Default::default()
        })
        .collect();
    t.adapters.last_mut().unwrap().up = true;
    v.history.push(sample);
    let page = Performance::default();
    let l = page.layout(&v).unwrap();
    let keys: Vec<_> = devices(l.s).map(Device::key).collect();
    assert!(keys[..l.visible].contains(&Key::Gpu(2)));
    let mut network = keys.into_iter().filter(|key| matches!(key, Key::Net(_)));
    assert_eq!(network.next(), Some(Key::Net(23)));
    assert_eq!(network.next(), Some(Key::Net(10)));
}

#[test]
fn partial_notches_and_keyboard_navigation_share_visible_hit_targets() {
    let mut v = view();
    v.history.push(frame(0, 40..64));
    let mut page = Performance::default();
    for _ in 0..3 {
        page.wheel(&v, -30);
    }
    assert_eq!(page.layout(&v).unwrap().first, 0);
    page.wheel(&v, -30);
    let row = page.layout(&v).unwrap().row(0);
    page.click(&v, row.x + 5, row.y + row.h - 1);
    assert_eq!(page.selected, Key::Net(40));
    page.navigate(&v, isize::MAX);
    let l = page.layout(&v).unwrap();
    assert_eq!(l.device.key(), Key::Net(63));
    assert_eq!(l.first + l.visible, l.count);
    let row = l.row(l.visible - 2);
    page.click(&v, row.x + 5, row.y);
    assert_eq!(page.selected, Key::Net(62));
    page.navigate(&v, isize::MIN);
    assert_eq!(page.layout(&v).unwrap().first, 0);
    assert_eq!(page.selected, Key::Cpu);
}

#[test]
fn logical_paging_has_reversible_controls_and_resets_when_leaving_device() {
    let mut v = view();
    v.history.push(frame(0, []));
    let mut page = Performance::default();
    let panel = |p: &Performance| Panel::new(&p.layout(&v).unwrap(), p);
    let click = |p: &mut Performance, r: Rect| p.click(&v, r.x + r.w / 2, r.y + r.h / 2);
    let [overall, logical] = panel(&page).modes();
    click(&mut page, logical);
    assert!(page.logical);
    let [prev, _, next] = panel(&page).paging();
    click(&mut page, next);
    assert_eq!(page.page, 1);
    click(&mut page, prev);
    assert_eq!(page.page, 0);
    click(&mut page, next);
    page.navigate(&v, 1);
    page.navigate(&v, -1);
    assert_eq!(page.page, 0);
    assert!(page.logical);
    click(&mut page, overall);
    assert!(!page.logical);
}

#[test]
fn every_core_is_reachable_once_without_clipping_or_overlap() {
    for area in [rect(230, 94, 572, 126), rect(300, 120, 1058, 402)] {
        for count in [1, 7, 16, 32, 64, 127, 256, 4096] {
            let mut next = 0;
            for page in 0..count {
                let grid = panel::Matrix::new(area, count, page, 84);
                let mut cells = Vec::new();
                for index in grid.range(count) {
                    assert_eq!(index, next);
                    next += 1;
                    let r = grid.cell(index);
                    assert!(r.w >= 76 && r.h >= 49);
                    assert!(area.contains(r.x, r.y));
                    assert!(area.contains(r.x + r.w - 1, r.y + r.h - 1));
                    assert!(
                        cells
                            .iter()
                            .all(|p: &Rect| p.y + p.h <= r.y || p.x + p.w <= r.x)
                    );
                    cells.push(r);
                }
                if next == count {
                    break;
                }
            }
            assert_eq!(next, count);
        }
    }
}
