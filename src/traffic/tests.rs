use super::*;
use crate::model::{Process, ProcessId};

fn snapshot(at_ms: u64, created: u64) -> Snapshot {
    Snapshot {
        at_ms,
        clock_ms: 0,
        cpu: None,
        cores: vec![],
        memory_used: 0,
        memory_total: 0,
        processes: vec![Process {
            id: ProcessId { pid: 77, created },
            name: "test".into(),
            parent_pid: 0,
            threads: 1,
            handles: 0,
            memory: 0,
            cpu: None,
            read_bps: None,
            write_bps: None,
        }],
        telemetry: Default::default(),
    }
}

fn rates(s: &Snapshot) -> (Option<u64>, Option<u64>) {
    let a = &s.telemetry.activity[&77];
    (a.rx_bps, a.tx_bps)
}

#[test]
fn counts_tcp_udp_both_families_without_double_counting_retransmits() {
    let mut window = Window::default();
    let mut s = snapshot(100, 12);
    window.finish(&mut s, true);
    assert_eq!(rates(&s), (None, None));
    for (i, id) in [10, 11, 26, 27, 42, 43, 58, 59].into_iter().enumerate() {
        account(&window.current, id, 13, &[77, 0, 0, 0, 1 << i, 1, 0, 0]);
    }
    for id in [12, 14, 18, 30, 34, 49] {
        account(&window.current, id, 14, &[77, 0, 0, 0, 99, 0, 0, 0]);
    }
    account(&window.current, 10, 14, &[77, 0, 0, 0, 11, 0, 0]);
    account(&window.current, 11, 14, &[77, 1, 0, 0, 12, 0, 0, 0]);
    let mut s = snapshot(2600, 12);
    s.telemetry.activity.entry(77).or_default().gpu = Some(30.0);
    window.finish(&mut s, true);
    assert_eq!(rates(&s), (Some(477), Some(443)));
    assert_eq!(s.telemetry.activity[&77].gpu, Some(30.0));
    assert_eq!(s.telemetry.activity.len(), 1);
    s.at_ms += 500;
    window.finish(&mut s, true);
    assert_eq!(rates(&s), (Some(0), Some(0)));
}

#[test]
fn pid_reuse_excludes_previous_and_late_deliveries() {
    let mut window = Window::default();
    window.finish(&mut snapshot(0, 10), true);
    let packet = [77, 0, 0, 0, 81, 0, 0, 0];
    account(&window.current, 10, 12, &packet);
    let mut s = snapshot(1000, 20);
    window.finish(&mut s, true);
    assert_eq!(rates(&s), (None, None));
    account(&window.current, 11, 19, &packet);
    account(&window.current, 10, 20, &packet);
    s.at_ms += 500;
    window.finish(&mut s, true);
    assert_eq!(rates(&s), (Some(0), Some(162)));
}

#[test]
fn lost_events_and_clock_reset_do_not_contaminate_the_next_window() {
    let mut window = Window::default();
    let mut s = snapshot(1000, 1);
    window.finish(&mut s, true);
    for (t, complete) in [(1500, false), (1500, true), (0, true)] {
        account(&window.current, 59, 10, &[77, 0, 0, 0, 0, 4, 0, 0]);
        s.at_ms = t;
        window.finish(&mut s, complete);
        assert_eq!(rates(&s), (None, None));
    }
    s.at_ms = 1000;
    window.finish(&mut s, true);
    assert_eq!(rates(&s), (Some(0), Some(0)));
}

#[test]
fn access_denial_removes_stale_rates_not_unrelated_activity() {
    let mut traffic = Traffic {
        trace: Some(Err(ERROR_ACCESS_DENIED)),
        ..Default::default()
    };
    let mut s = snapshot(100, 12);
    let a = s.telemetry.activity.entry(77).or_default();
    a.rx_bps = Some(200);
    a.tx_bps = Some(0);
    a.gpu = Some(30.0);
    traffic.sample(&mut s);
    assert_eq!(rates(&s), (None, None));
    assert_eq!(s.telemetry.activity[&77].gpu, Some(30.0));
    let status = s.telemetry.network_status.unwrap();
    assert!(status.contains("Performance Log Users"));
    assert!(traffic.retry_at.is_none());
}

#[test]
fn a_transient_tracing_error_keeps_the_same_retry_deadline_between_samples() {
    let mut traffic = Traffic {
        trace: Some(Err(
            windows_sys::Win32::Foundation::ERROR_WMI_INSTANCE_NOT_FOUND,
        )),
        ..Default::default()
    };
    let mut s = snapshot(0, 1);
    traffic.sample(&mut s);
    let deadline = traffic.retry_at.unwrap();
    s.at_ms = 500;
    traffic.sample(&mut s);
    assert_eq!(traffic.retry_at, Some(deadline));
    assert!(s.telemetry.activity.is_empty());
}

#[test]
#[ignore = "opens and closes a temporary real-time ETW session with the current token"]
fn current_token() {
    let mut traffic = Traffic::default();
    let mut s = snapshot(0, u64::MAX);
    traffic.sample(&mut s);
    match traffic.trace.as_ref().unwrap() {
        Ok(_) => {
            assert_eq!(rates(&s), (None, None));
            s.at_ms = 1000;
            traffic.sample(&mut s);
            assert_eq!(s.telemetry.network_status, None);
            assert_eq!(rates(&s), (Some(0), Some(0)));
            etw::assert_stopped(traffic.trace.take().unwrap().unwrap());
            eprintln!("ETW session started and stopped");
        }
        Err(ERROR_ACCESS_DENIED | ERROR_PRIVILEGE_NOT_HELD) => {
            let status = s.telemetry.network_status.unwrap();
            assert!(status.contains("Performance Log Users"));
            assert!(s.telemetry.activity.is_empty());
            eprintln!("ETW access denied for current token");
        }
        Err(code) => panic!("ETW error {code}"),
    }
}
