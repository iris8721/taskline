use crate::icon_store::{self, Catalog};
use crate::model::{Process, ProcessId, Snapshot};
use crate::telemetry::Telemetry;

use flate2::{Compression, bufread::GzDecoder, write::GzEncoder};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug)]
pub struct Capture {
    pub frames: Vec<Arc<Snapshot>>,
    pub icons: Catalog,
}

pub const MAX_FRAMES: usize = 601;
const HEADER: &[u8; 9] = b"TASKLINE\x03";
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXPANDED: u64 = 256 * 1024 * 1024;
const MAX_TELEMETRY: u64 = 4 * 1024 * 1024;
const MAX_DEVICE_ROWS: usize = 256 * 1024;
const MAX_CORES: usize = 4096;
const MAX_ROWS: usize = 1_000_000;
const MAX_NAME: usize = 1024;
const MAX_NAME_BYTES: usize = 4 * 1024 * 1024;
const NO_CPU: f32 = -1.0;

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn check_frames(count: usize) -> io::Result<()> {
    if !(1..=MAX_FRAMES).contains(&count) {
        return Err(invalid("Invalid recording length"));
    }
    Ok(())
}

fn invalid_percent(n: f32) -> bool {
    !(0.0..=100.0).contains(&n)
}

fn invalid_text(text: &str) -> bool {
    text.len() > 96 * 1024 || text.contains('\0')
}

#[derive(Default)]
struct Limits {
    last_ms: Option<u64>,
    rows: usize,
    device_rows: usize,
    name_bytes: usize,
    pids: HashSet<u32>,
}

impl Limits {
    fn frame(&mut self, frame: &Snapshot, count: usize) -> io::Result<()> {
        if self.last_ms.is_some_and(|last| last >= frame.at_ms) {
            return Err(invalid("Samples are out of order"));
        }
        if frame.memory_total == 0 || frame.memory_used > frame.memory_total {
            return Err(invalid("Invalid memory sample"));
        }
        if frame.cpu.is_some() == frame.cores.is_empty()
            || frame.cores.len() > MAX_CORES
            || frame
                .cores
                .iter()
                .chain(&frame.cpu)
                .copied()
                .any(invalid_percent)
        {
            return Err(invalid("Invalid CPU sample"));
        }
        if !(1..=u16::MAX as usize).contains(&count) || count > MAX_ROWS - self.rows {
            return Err(invalid("Invalid process count"));
        }
        self.rows += count;
        self.last_ms = Some(frame.at_ms);
        self.pids.clear();
        Ok(())
    }

    fn process(&mut self, p: &Process) -> io::Result<()> {
        if p.id.pid == 0 || !self.pids.insert(p.id.pid) {
            return Err(invalid("Invalid or duplicate process ID in sample"));
        }
        if p.cpu.is_some_and(invalid_percent) {
            return Err(invalid("Invalid process CPU sample"));
        }
        Ok(())
    }

    fn telemetry(&mut self, t: &Telemetry) -> io::Result<()> {
        self.device_rows += t.disks.len() + t.adapters.len() + t.gpus.len();
        for gpu in &t.gpus {
            self.device_rows += gpu.engines.len();
            if invalid_text(&gpu.name)
                || gpu.usage.is_some_and(invalid_percent)
                || gpu
                    .engines
                    .iter()
                    .any(|(name, &usage)| invalid_text(name) || invalid_percent(usage))
            {
                return Err(invalid("Invalid GPU sample"));
            }
        }
        if self.device_rows > MAX_DEVICE_ROWS {
            return Err(invalid("Too many device samples"));
        }
        for disk in &t.disks {
            if invalid_text(&disk.name)
                || disk.active.is_some_and(invalid_percent)
                || [disk.latency_ms, disk.queue]
                    .into_iter()
                    .flatten()
                    .any(|n| !n.is_finite() || n < 0.0)
            {
                return Err(invalid("Invalid disk sample"));
            }
        }
        if invalid_text(&t.cpu_name)
            || t.network_status.as_deref().is_some_and(invalid_text)
            || t.gpu_status.as_deref().is_some_and(invalid_text)
            || t.adapters
                .iter()
                .any(|a| invalid_text(&a.name) || invalid_text(&a.description))
        {
            return Err(invalid("Invalid hardware description"));
        }
        for (pid, p) in &t.activity {
            if !self.pids.contains(pid)
                || p.gpu.is_some_and(invalid_percent)
                || p.path.as_deref().is_some_and(invalid_text)
                || p.app_id.as_deref().is_some_and(invalid_text)
                || p.user.as_deref().is_some_and(invalid_text)
                || p.publisher.as_deref().is_some_and(invalid_text)
            {
                return Err(invalid("Invalid process activity"));
            }
        }
        Ok(())
    }

    fn name(&mut self, index: usize, len: usize) -> io::Result<()> {
        if index >= u16::MAX as usize
            || !(1..=MAX_NAME).contains(&len)
            || len > MAX_NAME_BYTES - self.name_bytes
        {
            return Err(invalid("Invalid process name table"));
        }
        self.name_bytes += len;
        Ok(())
    }
}

struct Limited<W> {
    inner: W,
    left: u64,
}

impl<W: Write> Write for Limited<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.left {
            return Err(invalid("Recording too large"));
        }
        let n = self.inner.write(bytes)?;
        self.left -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

// A single checksummed gzip member, with little-endian fields. Name ID zero
// introduces a UTF-8 name; subsequent references use its one-based index.
// V2 appends a u32 length and UTF-8 telemetry JSON after each process table.
// V3 stores a single dictionary of fixed-size icon pixels after all frames.
macro_rules! put {
    ($out:expr, $($number:expr),+ $(,)?) => {{
        $($out.write_all(&($number).to_le_bytes())?;)+
    }};
}

macro_rules! get {
    ($src:expr, $ty:ty) => {{
        let mut bytes = [0; size_of::<$ty>()];
        $src.read_exact(&mut bytes)?;
        <$ty>::from_le_bytes(bytes)
    }};
}

fn encode(file: &mut File, frames: &[Arc<Snapshot>], icons: &Catalog) -> io::Result<()> {
    check_frames(frames.len())?;
    let mut file = Limited {
        inner: file,
        left: MAX_BYTES,
    };
    file.write_all(HEADER)?;
    let mut out = BufWriter::new(Limited {
        inner: GzEncoder::new(file, Compression::fast()),
        left: MAX_EXPANDED,
    });
    let mut payload = Vec::new();
    let mut limits = Limits::default();
    let mut names: HashMap<&str, u16> = HashMap::new();
    put!(out, frames.len() as u16);
    for frame in frames {
        limits.frame(frame, frame.processes.len())?;
        put!(
            out,
            frame.at_ms,
            frame.clock_ms,
            frame.memory_used,
            frame.memory_total,
            frame.cpu.unwrap_or(NO_CPU),
            frame.cores.len() as u16
        );
        for core in &frame.cores {
            put!(out, core);
        }
        put!(out, frame.processes.len() as u16);
        for p in &frame.processes {
            limits.process(p)?;
            put!(
                out,
                p.id.pid,
                p.id.created,
                p.parent_pid,
                p.threads,
                p.handles,
                p.memory,
                p.cpu.unwrap_or(NO_CPU)
            );
            let flags = u8::from(p.read_bps.is_some()) | (u8::from(p.write_bps.is_some()) << 1);
            put!(out, flags);
            if let Some(read) = p.read_bps {
                put!(out, read);
            }
            if let Some(write) = p.write_bps {
                put!(out, write);
            }
            let name = p.name.as_ref();
            if let Some(&id) = names.get(name) {
                put!(out, id);
            } else {
                limits.name(names.len(), name.len())?;
                if name.contains('\0') {
                    return Err(invalid("Invalid process name"));
                }
                names.insert(name, (names.len() + 1) as u16);
                put!(out, 0u16, name.len() as u16);
                out.write_all(name.as_bytes())?;
            }
        }
        // JSON maps non-finite floats to null, so validation must precede encoding.
        limits.telemetry(&frame.telemetry)?;
        payload.clear();
        serde_json::to_writer(
            Limited {
                inner: &mut payload,
                left: MAX_TELEMETRY,
            },
            &frame.telemetry,
        )?;
        put!(out, payload.len() as u32);
        out.write_all(&payload)?;
    }
    let used = icon_store::for_frames(icons, frames);
    icon_store::write(&mut out, &used)?;
    out.into_inner()?.inner.finish()?;
    Ok(())
}

pub fn save(path: &Path, frames: &[Arc<Snapshot>], icons: &Catalog) -> io::Result<()> {
    write_atomic(path, |file| encode(file, frames, icons))
}

pub(crate) fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    for _ in 0..32 {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_file_name(format!(".taskline-{}-{id}.tmp", std::process::id()));
        let mut file = match File::create_new(&temp) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            result => result?,
        };
        let result = write(&mut file).and_then(|()| file.sync_all());
        drop(file);
        let result = result.and_then(|()| fs::rename(&temp, path));
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        return result;
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

fn read_cpu(src: &mut impl Read) -> io::Result<Option<f32>> {
    let value = get!(src, f32);
    Ok((value != NO_CPU).then_some(value))
}

fn decode(src: &mut impl Read, has_telemetry: bool) -> io::Result<Vec<Arc<Snapshot>>> {
    let count = get!(src, u16) as usize;
    check_frames(count)?;
    let mut frames = Vec::with_capacity(count);
    let mut limits = Limits::default();
    let mut names: Vec<Arc<str>> = Vec::new();
    let mut scratch = [0; MAX_NAME];
    let mut payload = Vec::new();
    for _ in 0..count {
        let mut frame = Snapshot {
            at_ms: get!(src, u64),
            clock_ms: get!(src, u64),
            memory_used: get!(src, u64),
            memory_total: get!(src, u64),
            cpu: read_cpu(src)?,
            cores: Vec::new(),
            processes: Vec::new(),
            telemetry: Telemetry::default(),
        };
        let cores = get!(src, u16) as usize;
        if cores > MAX_CORES {
            return Err(invalid("Too many CPU cores"));
        }
        frame.cores.reserve_exact(cores);
        for _ in 0..cores {
            frame.cores.push(get!(src, f32));
        }
        let rows = get!(src, u16) as usize;
        limits.frame(&frame, rows)?;
        frame.processes.reserve_exact(rows);
        for _ in 0..rows {
            let id = ProcessId {
                pid: get!(src, u32),
                created: get!(src, u64),
            };
            let parent_pid = get!(src, u32);
            let threads = get!(src, u32);
            let handles = get!(src, u32);
            let memory = get!(src, u64);
            let cpu = read_cpu(src)?;
            let flags = get!(src, u8);
            if flags > 3 {
                return Err(invalid("Invalid process I/O sample"));
            }
            let read_bps = if flags & 1 != 0 {
                Some(get!(src, u64))
            } else {
                None
            };
            let write_bps = if flags & 2 != 0 {
                Some(get!(src, u64))
            } else {
                None
            };
            let name_id = get!(src, u16) as usize;
            let name = if name_id == 0 {
                let len = get!(src, u16) as usize;
                limits.name(names.len(), len)?;
                src.read_exact(&mut scratch[..len])?;
                let text = std::str::from_utf8(&scratch[..len])
                    .map_err(|_| invalid("Invalid UTF-8 process name"))?;
                if text.contains('\0') {
                    return Err(invalid("Invalid process name"));
                }
                let name: Arc<str> = Arc::from(text);
                names.push(name.clone());
                name
            } else {
                names
                    .get(name_id - 1)
                    .ok_or_else(|| invalid("Unknown process name"))?
                    .clone()
            };
            let process = Process {
                id,
                name,
                parent_pid,
                threads,
                handles,
                memory,
                cpu,
                read_bps,
                write_bps,
            };
            limits.process(&process)?;
            frame.processes.push(process);
        }
        if has_telemetry {
            let len = get!(src, u32);
            if u64::from(len) > MAX_TELEMETRY {
                return Err(invalid("Telemetry sample too large"));
            }
            payload.resize(len as usize, 0);
            src.read_exact(&mut payload)?;
            frame.telemetry = serde_json::from_slice(&payload)
                .map_err(|_| invalid("Invalid recording telemetry"))?;
            limits.telemetry(&frame.telemetry)?;
        }
        frames.push(Arc::new(frame));
    }
    Ok(frames)
}

fn check_end(src: &mut BufReader<io::Take<impl Read>>) -> io::Result<()> {
    if !src.fill_buf()?.is_empty() || src.get_ref().limit() == 0 {
        return Err(invalid("Recording contains excess data"));
    }
    Ok(())
}

pub fn load(path: &Path) -> io::Result<Capture> {
    let file = File::open(path)?;
    if file.metadata()?.len() > MAX_BYTES {
        return Err(invalid("Recording too large"));
    }
    let mut src = BufReader::new(file.take(MAX_BYTES + 1));
    let mut header = [0; HEADER.len()];
    src.read_exact(&mut header)?;
    let has_telemetry = match &header {
        HEADER | b"TASKLINE\x02" => true,
        b"TASKLINE\x01" => false,
        _ => return Err(invalid("Unsupported Taskline recording or version")),
    };
    let mut data = BufReader::new(GzDecoder::new(&mut src).take(MAX_EXPANDED + 1));
    let frames = decode(&mut data, has_telemetry)?;
    let icons = if &header == HEADER {
        icon_store::read(&mut data)?
    } else {
        Catalog::new()
    };
    // Read through the gzip trailer to verify the CRC, then reject extra members.
    check_end(&mut data)?;
    check_end(&mut src)?;
    Ok(Capture { frames, icons })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{Activity, Adapter, Disk, Gpu, Memory};

    fn with_file(test: impl FnOnce(&Path)) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("taskline-test-{}-{id}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("history.taskline");
        test(&path);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    fn sample(at_ms: u64) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            at_ms,
            clock_ms: 1_731_234_567_890 + at_ms,
            cpu: (at_ms != 0).then_some(50.0),
            cores: if at_ms == 0 { vec![] } else { vec![0.0, 100.0] },
            memory_used: 5 << 30,
            memory_total: 8 << 30,
            processes: vec![Process {
                id: ProcessId {
                    pid: 412,
                    created: 133_881_234_567_891_237,
                },
                name: Arc::from("Résumé.exe"),
                parent_pid: 4,
                threads: 12,
                handles: 900,
                memory: 1 << 28,
                cpu: (at_ms != 0).then_some(13.875),
                read_bps: (at_ms != 0).then_some(6_000_000_001),
                write_bps: (at_ms != 0).then_some(0),
            }],
            telemetry: Telemetry::default(),
        })
    }

    fn fixture(header: &[u8], suffix: &[u8]) -> io::Result<Vec<u8>> {
        let mut data = GzEncoder::new(header.to_vec(), Compression::fast());
        put!(
            data,
            1u16,
            0u64,
            1_731_234_567_890u64,
            5u64 << 30,
            8u64 << 30,
            -1.0f32,
            0u16,
            1u16,
            412u32,
            133_881_234_567_891_237u64,
            4u32,
            12u32,
            900u32,
            1u64 << 28,
            -1.0f32,
            0u8,
            0u16,
            12u16
        );
        data.write_all("Résumé.exe".as_bytes())?;
        data.write_all(suffix)?;
        data.finish()
    }

    #[test]
    fn reads_v1_without_inventing_telemetry_and_rejects_unknown_versions() {
        with_file(|path| {
            fs::write(path, fixture(b"TASKLINE\x01", &[]).unwrap()).unwrap();
            assert_eq!(load(path).unwrap().frames, [sample(0)]);
            let json = serde_json::to_vec(&Telemetry::default()).unwrap();
            let mut payload = (json.len() as u32).to_le_bytes().to_vec();
            payload.extend(json);
            fs::write(path, fixture(b"TASKLINE\x02", &payload).unwrap()).unwrap();
            let old = load(path).unwrap();
            assert_eq!(old.frames, [sample(0)]);
            assert!(old.icons.is_empty());
            fs::write(path, fixture(b"TASKLINE\x04", &[]).unwrap()).unwrap();
            assert_eq!(load(path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        });
    }

    #[test]
    fn old_combined_gpu_counters_are_not_treated_as_vram() {
        let activity: Activity =
            serde_json::from_str(r#"{"gpu_memory":53687091200,"gpu":12.5}"#).unwrap();
        assert_eq!(activity.gpu, Some(12.5));
        assert_eq!(
            activity.gpu_dedicated,
            crate::telemetry::GpuBytes::Unavailable
        );
        assert_eq!(activity.gpu_shared, crate::telemetry::GpuBytes::Unavailable);
    }

    #[test]
    fn records_hardware_and_process_activity_without_command_lines() {
        with_file(|path| {
            let mut frame = sample(500);
            let secret = "private-command-argument";
            let t = &mut Arc::get_mut(&mut frame).unwrap().telemetry;
            t.cpu_name = "Test CPU".into();
            t.cpu_mhz = Some(4200);
            t.interval_ms = 500;
            t.uptime_ms = 10_500;
            t.memory = Some(Memory {
                commit: 9 << 30,
                limit: 16 << 30,
                slots: Some((2, 4)),
                ..Memory::default()
            });
            t.disks.push(Disk {
                name: "Disk 1".into(),
                active: Some(100.0),
                latency_ms: Some(123.25),
                queue: Some(0.0),
                ..Disk::default()
            });
            t.adapters.push(Adapter {
                id: u64::MAX,
                up: true,
                link_bps: 10_000_000_000,
                rx_bps: Some(0),
                ..Adapter::default()
            });
            t.gpus.push(Gpu {
                usage: Some(35.125),
                engines: [("3D".into(), 35.125), ("Copy".into(), 0.1)].into(),
                dedicated: Some(1 << 34),
                ..Gpu::default()
            });
            t.activity.insert(
                412,
                Activity {
                    path: Some(r"C:\apps\Résumé.exe".into()),
                    user: Some("Test".into()),
                    publisher: Some("Publisher".into()),
                    command: Some(secret.into()),
                    classes: crate::highlight::Kind::Packaged.bit(),
                    app_id: Some("Example!App".into()),
                    gpu: Some(10.5),
                    gpu_dedicated: crate::telemetry::GpuBytes::Recovered(1 << 33),
                    gpu_shared: crate::telemetry::GpuBytes::Measured(1 << 25),
                    rx_bps: Some((1 << 56) + 1),
                    tx_bps: Some(0),
                },
            );
            let mut icons = Catalog::from([("app:Example!App".to_owned(), Arc::from([127; 1024]))]);
            icons.insert("unrelated-startup.exe".to_owned(), Arc::from([14; 1024]));
            save(path, &[sample(0), frame.clone()], &icons).unwrap();
            icons.remove("unrelated-startup.exe");
            let bytes = fs::read(path).unwrap();
            assert_eq!(&bytes[..HEADER.len()], HEADER);
            let mut data = Vec::new();
            GzDecoder::new(&bytes[HEADER.len()..])
                .read_to_end(&mut data)
                .unwrap();
            assert!(!data.windows(secret.len()).any(|s| s == secret.as_bytes()));
            let t = &mut Arc::get_mut(&mut frame).unwrap().telemetry;
            t.activity.get_mut(&412).unwrap().command = None;
            let recording = load(path).unwrap();
            assert_eq!(recording.frames, [sample(0), frame]);
            assert_eq!(recording.icons, icons);
        });
    }

    #[test]
    fn supports_five_minutes_at_half_second_intervals() {
        with_file(|path| {
            let mut frames: Vec<_> = (0..=600).map(|i| sample(i * 500)).collect();
            save(path, &frames, &Catalog::new()).unwrap();
            assert_eq!(load(path).unwrap().frames, frames);
            frames.push(sample(300_500));
            assert!(save(path, &frames, &Catalog::new()).is_err());
        });
    }

    #[test]
    fn rejects_invalid_metrics_unknown_pids_and_oversized_payloads() {
        with_file(|path| {
            let mut frame = sample(0);
            let t = &mut Arc::get_mut(&mut frame).unwrap().telemetry;
            t.disks.push(Disk {
                queue: Some(f32::NAN),
                ..Disk::default()
            });
            assert!(save(path, &[frame], &Catalog::new()).is_err());

            for (pid, gpu) in [(412, 100.5), (413, 0.0)] {
                let mut t = Telemetry::default();
                t.activity.insert(
                    pid,
                    Activity {
                        gpu: Some(gpu),
                        ..Activity::default()
                    },
                );
                let json = serde_json::to_vec(&t).unwrap();
                let mut suffix = (json.len() as u32).to_le_bytes().to_vec();
                suffix.extend(json);
                fs::write(path, fixture(HEADER, &suffix).unwrap()).unwrap();
                assert_eq!(load(path).unwrap_err().kind(), io::ErrorKind::InvalidData);
            }
            fs::write(path, fixture(HEADER, &u32::MAX.to_le_bytes()).unwrap()).unwrap();
            assert_eq!(load(path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        });
    }

    #[test]
    fn preserves_irregular_samples_and_shares_names() {
        with_file(|path| {
            let mut reset = sample(4299);
            Arc::get_mut(&mut reset).unwrap().processes[0].read_bps = None;
            let frames = [sample(0), sample(1031), reset];
            save(path, &frames, &Catalog::new()).unwrap();
            let replay = load(path).unwrap().frames;
            assert_eq!(replay, frames);
            assert!(Arc::ptr_eq(
                &replay[0].processes[0].name,
                &replay[2].processes[0].name
            ));
        });
    }

    #[test]
    fn rejects_interrupted_corrupt_and_appended_recordings() {
        with_file(|path| {
            save(path, &[sample(100)], &Catalog::new()).unwrap();
            let mut bytes = fs::read(path).unwrap();
            let len = bytes.len();
            for end in [0, len / 2, len - 1] {
                fs::write(path, &bytes[..end]).unwrap();
                assert!(load(path).is_err());
            }
            bytes[len - 8] ^= 1;
            fs::write(path, &bytes).unwrap();
            assert!(load(path).is_err());
            bytes[len - 8] ^= 1;
            bytes.push(0);
            fs::write(path, &bytes).unwrap();
            assert!(load(path).is_err());
        });
    }

    #[test]
    fn failed_write_never_publishes_a_partial_file() {
        with_file(|path| {
            fs::write(path, b"original").unwrap();
            let err = write_atomic(path, |file| {
                file.write_all(b"partial")?;
                Err(io::ErrorKind::WriteZero.into())
            })
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::WriteZero);
            assert_eq!(fs::read(path).unwrap(), b"original");
        });
    }

    #[test]
    fn failed_save_leaves_previous_recording_and_no_temporary_files() {
        with_file(|path| {
            let icons = Catalog::new();
            save(path, &[sample(0)], &icons).unwrap();
            let original = [sample(4000)];
            save(path, &original, &icons).unwrap();
            assert!(save(path, &[sample(20), sample(20)], &icons).is_err());
            let mut bad = sample(40);
            Arc::get_mut(&mut bad).unwrap().processes[0].cpu = Some(f32::NAN);
            assert!(save(path, &[sample(20), bad], &icons).is_err());
            assert_eq!(load(path).unwrap().frames, original);
        });
    }
}
