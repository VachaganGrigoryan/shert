use super::*;
use std::{
    io::{Seek, SeekFrom},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

const STREAM: &str = "stream.log";
const EVENT_FILE: &str = "events.json";
const HEADER_LEN: usize = 21;
const MAX_FRAME: usize = 16 * 1024;
const EVENT_LIMIT: usize = 256;

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u128::from(u64::MAX)) as u64
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeEvent {
    pub sequence: u64,
    pub timestamp: u64,
    pub action: String,
    pub id: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub exit_code: Option<i32>,
}

fn journal(root: &Path) -> Result<Vec<RuntimeEvent>> {
    match File::open(root.join(EVENT_FILE)) {
        Ok(file) => Ok(serde_json::from_reader(file)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

pub fn event_cursor(root: &Path) -> Result<u64> {
    Ok(journal(root)?.last().map_or(0, |event| event.sequence))
}

pub fn events_after(root: &Path, cursor: u64) -> Result<Vec<RuntimeEvent>> {
    let events = journal(root)?;
    ensure!(
        cursor == 0
            || events
                .first()
                .is_none_or(|event| cursor.saturating_add(1) >= event.sequence),
        "container event cursor exceeded retained history"
    );
    Ok(events
        .into_iter()
        .filter(|event| event.sequence > cursor)
        .collect())
}

pub(super) fn record_event(root: &Path, state: &Record, action: &str) {
    let Some(launch) = &state.launch else { return };
    let action_result = || -> Result<()> {
        let _lock = lock_file(&root.join(".events.lock"))?;
        let mut events = journal(root)?;
        let sequence = events.last().map_or(1, |event| event.sequence + 1);
        if events.len() >= EVENT_LIMIT {
            events.remove(0);
        }
        events.push(RuntimeEvent {
            sequence,
            timestamp: now(),
            action: action.into(),
            id: state.id.clone(),
            name: launch.name.clone().unwrap_or_else(|| state.id.clone()),
            labels: launch.metadata.labels.clone(),
            exit_code: state.exit_code,
        });
        let file = tempfile::NamedTempFile::new_in(root)?;
        serde_json::to_writer(file.as_file(), &events)?;
        file.as_file().sync_all()?;
        file.persist(root.join(EVENT_FILE))?;
        File::open(root)?.sync_all()?;
        Ok(())
    };
    if let Err(error) = action_result() {
        eprintln!("shert: record container event: {error:#}");
    }
}

pub(super) type Recorder = Arc<Mutex<File>>;

pub(super) fn open_recorder(directory: &Path) -> Result<Recorder> {
    // Bytes inherited from M3 have no timestamp or a cross-stream ordering.
    // Keep the original raw files for local CLI attach and retain the prefix
    // lengths in the framed stream so API and Compose readers can replay them.
    let path = directory.join(STREAM);
    if !path.try_exists()? {
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        for raw in [STDOUT_LOG, STDERR_LOG] {
            file.write_all(&fs::metadata(directory.join(raw))?.len().to_be_bytes())?;
        }
        file.as_file().sync_all()?;
        file.persist(path)?;
    }
    Ok(Arc::new(Mutex::new(append_log(directory, STREAM)?)))
}

pub(super) fn append_frame(
    recorder: &Recorder,
    stderr: bool,
    generation: u64,
    data: &[u8],
) -> io::Result<()> {
    let mut file = recorder
        .lock()
        .map_err(|_| io::Error::other("log writer poisoned"))?;
    let mut frame = Vec::with_capacity(HEADER_LEN + data.len());
    frame.extend_from_slice(&generation.to_be_bytes());
    frame.extend_from_slice(&now().to_be_bytes());
    frame.push(u8::from(stderr));
    frame.extend_from_slice(&(data.len() as u32).to_be_bytes());
    frame.extend_from_slice(data);
    file.write_all(&frame)
}

#[derive(Clone, Copy)]
pub enum LogMode {
    Snapshot,
    Follow,
    Attach {
        history: bool,
    },
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    AttachGeneration {
        generation: u64,
        history: bool,
    },
}

pub struct LogChunk {
    pub stderr: bool,
    pub data: Vec<u8>,
    pub timestamp: Option<u64>,
}

pub enum LogPoll {
    Chunk(LogChunk),
    Pending,
    End,
}

pub struct LogReader {
    directory: PathBuf,
    id: String,
    raw: [(File, u64); 2],
    file: Option<File>,
    limit: Option<u64>,
    generation: u64,
    min_timestamp: u64,
    mode: LogMode,
    newer_generation: bool,
}

pub fn log_reader(root: &Path, id: &str, mode: LogMode) -> Result<LogReader> {
    let id = lifecycle::resolve_id(root, id)?;
    let directory = container_directory(root, &id)?;
    let action = action_lock(&directory)?;
    let record = container_record(&directory, &id)?;
    let raw = [
        File::open(directory.join(STDOUT_LOG))?,
        File::open(directory.join(STDERR_LOG))?,
    ];
    let path = directory.join(STREAM);
    let file = match File::open(&path) {
        Ok(file) => Some(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let [a, b] = raw;
    let mut reader = LogReader {
        directory,
        id,
        raw: [(a, 0), (b, 0)],
        file: None,
        limit: None,
        generation: record.generation,
        min_timestamp: 0,
        mode,
        newer_generation: false,
    };
    if let LogMode::Attach { history } = mode {
        if !matches!(
            record.status,
            Status::Starting | Status::Running | Status::Stopping
        ) {
            reader.generation += 1;
        }
        if !history {
            reader.min_timestamp = now();
        }
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if let LogMode::AttachGeneration {
        generation,
        history,
    } = mode
    {
        reader.generation = generation;
        if !history {
            reader.min_timestamp = now();
        }
    }
    if let Some(file) = file {
        reader.set_file(file)?;
    } else if reader.includes_legacy() {
        for (file, remaining) in &mut reader.raw {
            *remaining = file.metadata()?.len();
        }
    }
    drop(action);
    Ok(reader)
}

impl LogReader {
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }
    fn includes_legacy(&self) -> bool {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if matches!(self.mode, LogMode::AttachGeneration { .. }) {
            return false;
        }
        self.min_timestamp == 0
    }

    fn set_file(&mut self, mut file: File) -> Result<()> {
        let legacy = self.includes_legacy();
        for (raw, remaining) in &mut self.raw {
            let mut buf = [0u8; 8];
            file.read_exact(&mut buf)?;
            if legacy {
                *remaining = u64::from_be_bytes(buf).saturating_sub(raw.stream_position()?);
            }
        }
        if matches!(self.mode, LogMode::Snapshot) {
            self.limit = Some(file.metadata()?.len());
        }
        self.file = Some(file);
        Ok(())
    }

    fn read_frame(&mut self) -> Result<Option<(u64, LogChunk)>> {
        let Some(file) = &mut self.file else {
            return Ok(None);
        };
        let offset = file.stream_position()?;
        let read = (|| -> Result<_> {
            let mut header = [0; HEADER_LEN];
            file.read_exact(&mut header)?;
            let generation = u64::from_be_bytes(header[0..8].try_into()?);
            let time = u64::from_be_bytes(header[8..16].try_into()?);
            let length = u32::from_be_bytes(header[17..21].try_into()?) as usize;
            ensure!(length <= MAX_FRAME && header[16] <= 1, "invalid log frame");
            let mut data = vec![0; length];
            file.read_exact(&mut data)?;
            Ok((
                generation,
                LogChunk {
                    stderr: header[16] == 1,
                    data,
                    timestamp: Some(time),
                },
            ))
        })();
        match read {
            Ok(frame)
                if self.limit.is_none_or(|limit| {
                    offset + HEADER_LEN as u64 + frame.1.data.len() as u64 <= limit
                }) =>
            {
                Ok(Some(frame))
            }
            Ok(_) => Ok(None),
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|io| io.kind() == io::ErrorKind::UnexpectedEof) =>
            {
                file.seek(SeekFrom::Start(offset))?;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn read_chunk(&mut self) -> Result<Option<LogChunk>> {
        if self.newer_generation {
            return Ok(None);
        }
        for (index, (file, remaining)) in self.raw.iter_mut().enumerate() {
            if *remaining > 0 {
                let mut data = vec![0; (*remaining).min(MAX_FRAME as u64) as usize];
                file.read_exact(&mut data)?;
                *remaining -= data.len() as u64;
                return Ok(Some(LogChunk {
                    stderr: index == 1,
                    data,
                    timestamp: None,
                }));
            }
        }
        while let Some((generation, chunk)) = self.read_frame()? {
            if !matches!(self.mode, LogMode::Snapshot) && generation > self.generation {
                self.newer_generation = true;
                return Ok(None);
            }
            if matches!(self.mode, LogMode::Attach { history: false })
                && (generation != self.generation
                    || chunk.timestamp.unwrap_or_default() < self.min_timestamp)
            {
                continue;
            }
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            if matches!(self.mode, LogMode::AttachGeneration { generation: expected, .. } if expected != generation)
                || (matches!(self.mode, LogMode::AttachGeneration { history: false, .. })
                    && chunk.timestamp.unwrap_or_default() < self.min_timestamp)
            {
                continue;
            }
            return Ok(Some(chunk));
        }
        Ok(None)
    }

    pub fn poll(&mut self) -> Result<LogPoll> {
        if let Some(chunk) = self.read_chunk()? {
            return Ok(LogPoll::Chunk(chunk));
        }
        if self.newer_generation || matches!(self.mode, LogMode::Snapshot) {
            return Ok(LogPoll::End);
        }
        let record = match container_record(&self.directory, &self.id) {
            Ok(record) => record,
            Err(error) if is_missing(&error) => return Ok(LogPoll::End),
            Err(error) => return Err(error),
        };
        if self.file.is_none() {
            match File::open(self.directory.join(STREAM)) {
                Ok(file) => self.set_file(file)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let active = record.generation == self.generation
            && matches!(
                record.status,
                Status::Starting | Status::Running | Status::Stopping
            );
        // A killed Darwin supervisor cannot publish terminal state. Once its
        // ownership lock is released there can be no more log writes by it.
        let active = if active && record.darwin && record.status != Status::Starting {
            match optional_owner(&self.directory)? {
                Some(owner) => try_lock(owner)?.is_none(),
                None => false,
            }
        } else {
            active
        };
        // A final write can race the first read and the liveness check.
        if let Some(chunk) = self.read_chunk()? {
            return Ok(LogPoll::Chunk(chunk));
        }
        let prestart =
            matches!(self.mode, LogMode::Attach { .. }) && record.generation < self.generation;
        Ok(if active || prestart {
            LogPoll::Pending
        } else {
            LogPoll::End
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prestart_attach_receives_first_frame_and_stops_before_later_run() -> Result<()> {
        let root = tempfile::tempdir()?;
        let instance = Instance::new(root.path(), false, Kind::Container, Network::None)?;
        let mut stream = log_reader(
            root.path(),
            &instance.id,
            LogMode::Attach { history: false },
        )?;
        assert!(matches!(stream.poll()?, LogPoll::Pending));

        let output = open_recorder(&instance.directory)?;
        append_frame(&output, false, 1, b"first\0bytes")?;
        append_frame(&output, true, 1, b"stderr")?;
        append_frame(&output, false, 2, b"later")?;
        instance.with_resources(|state, _| {
            state.generation = 2;
            state.status = Status::Running;
            state.save(&instance.directory)
        })?;

        assert!(matches!(stream.poll()?, LogPoll::Chunk(chunk)
            if !chunk.stderr && chunk.data == b"first\0bytes" && chunk.timestamp.is_some()));
        assert!(matches!(stream.poll()?, LogPoll::Chunk(chunk)
            if chunk.stderr && chunk.data == b"stderr"));
        assert!(matches!(stream.poll()?, LogPoll::End));
        Ok(())
    }

    #[test]
    fn foreground_darwin_stream_ends_when_the_supervisor_releases_ownership() -> Result<()> {
        let root = tempfile::tempdir()?;
        let instance = Instance::new(root.path(), false, Kind::Container, Network::None)?;
        instance.with_resources(|state, _| {
            state.darwin = true;
            state.status = Status::Running;
            state.generation = 1;
            state.save(&instance.directory)
        })?;
        let mut stream = log_reader(
            root.path(),
            &instance.id,
            LogMode::Attach { history: false },
        )?;
        let output = open_recorder(&instance.directory)?;
        assert!(matches!(stream.poll()?, LogPoll::Pending));
        append_frame(&output, false, 1, b"last line\n")?;
        drop(instance);
        assert!(matches!(stream.poll()?, LogPoll::Chunk(chunk) if chunk.data == b"last line\n"));
        assert!(matches!(stream.poll()?, LogPoll::End));
        Ok(())
    }

    #[test]
    fn structured_snapshot_keeps_legacy_prefix_and_bounds_new_output() -> Result<()> {
        let root = tempfile::tempdir()?;
        let instance = Instance::new(root.path(), false, Kind::Container, Network::None)?;
        append_log(&instance.directory, STDOUT_LOG)?.write_all(b"legacy")?;
        let output = open_recorder(&instance.directory)?;
        append_log(&instance.directory, STDOUT_LOG)?.write_all(b"framed")?;
        append_frame(&output, false, 1, b"framed")?;
        let mut stream = log_reader(root.path(), &instance.id, LogMode::Snapshot)?;
        append_frame(&output, false, 1, b"too late")?;

        assert!(matches!(stream.poll()?, LogPoll::Chunk(chunk)
            if chunk.data == b"legacy" && chunk.timestamp.is_none()));
        assert!(matches!(stream.poll()?, LogPoll::Chunk(chunk)
            if chunk.data == b"framed" && chunk.timestamp.is_some()));
        assert!(matches!(stream.poll()?, LogPoll::End));
        Ok(())
    }

    #[test]
    fn journal_uses_store_cursor_and_keeps_project_labels() -> Result<()> {
        let root = tempfile::tempdir()?;
        let launch = Launch {
            name: Some("fixture-web-1".into()),
            image: "fixture".into(),
            command: vec!["/fixture".into()],
            env: Vec::new(),
            workdir: "/".into(),
            user: String::new(),
            interactive: false,
            tty: false,
            mounts: Vec::new(),
            health: None,
            metadata: LaunchMetadata {
                labels: BTreeMap::from([("com.docker.compose.project".into(), "fixture".into())]),
                ..LaunchMetadata::default()
            },
        };
        assert_eq!(0, event_cursor(root.path())?);
        let id = create(root.path(), false, Network::None, launch, |_| Ok(()))?;
        let cursor = event_cursor(root.path())?;
        let history = events_after(root.path(), 0)?;
        assert_eq!(1, history.len());
        assert_eq!("create", history[0].action);
        assert_eq!(id, history[0].id);
        assert_eq!("fixture", history[0].labels["com.docker.compose.project"]);
        remove(root.path(), &id)?;
        let events = events_after(root.path(), cursor)?;
        assert_eq!(1, events.len());
        assert_eq!("destroy", events[0].action);
        Ok(())
    }
}
