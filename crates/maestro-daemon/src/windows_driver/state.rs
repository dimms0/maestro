use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;

use super::ffi::*;
use super::log_driver_warn;
use crate::ring::{Link, Producer, proto};
use crate::shm::{self, Event, Process, Section};

pub struct DaemonLink {
    wake: Arc<Event>,
    daemon: Arc<Process>,
}

impl Link for DaemonLink {
    fn wake(&self) {
        self.wake.set();
    }

    fn alive(&self) -> bool {
        self.daemon.alive()
    }
}

const REOPEN_RETRY: Duration = Duration::from_secs(1);

struct Ring {
    producer: Producer<Section, DaemonLink>,
    id: u32,
    pid: u32,
}

// Boxed and handed to winmm through `dwUser`,
// so every open/close pair owns exactly one allocation
pub struct OutClient {
    ring: ArcSwap<Ring>,
    port: u8,
    last_reopen: Mutex<Option<Instant>>,
    pub callback: usize,
    pub instance: usize,
    pub hmidi: usize,
    pub flags: u32,
}

impl OutClient {
    pub fn push(&self, f: impl Fn(&Producer<Section, DaemonLink>) -> bool) {
        // Push through the current ring and, once the daemon has closed it,
        // through a freshly opened one
        if !f(&self.ring.load().producer)
            && let Some(ring) = self.reopen()
        {
            f(&ring.producer);
        }
    }

    #[cold]
    fn reopen(&self) -> Option<Arc<Ring>> {
        // Another thread is already reopening, this message is dropped
        let mut last = self.last_reopen.try_lock().ok()?;
        let current = self.ring.load_full();
        if !current.producer.is_closed() {
            return Some(current);
        }
        if last.is_some_and(|at| at.elapsed() < REOPEN_RETRY) {
            return None;
        }
        *last = Some(Instant::now());

        let ring = Arc::new(get_state().open_ring(self.port).ok()??);
        self.ring.store(ring.clone());
        Some(ring)
    }
}

// shortcut: reads have no timeout, so a hung maestrod stalls midiOutOpen
struct Connection {
    stream: File,
    pid: u32,
    ports: u8,
    name: String,
    wake: Arc<Event>,
    daemon: Arc<Process>,
}

impl Connection {
    fn connect() -> io::Result<Self> {
        let mut stream = shm::connect_pipe(&shm::pipe_name())?;

        let mut head = [0u8; 6];
        stream.read_exact(&mut head)?;
        let ports = head[0];
        let pid = u32::from_le_bytes([head[1], head[2], head[3], head[4]]);
        let mut name = vec![0; head[5] as usize];
        stream.read_exact(&mut name)?;

        Ok(Self {
            wake: Arc::new(Event::open(&shm::wake_name(pid))?),
            daemon: Arc::new(Process::open(pid)?),
            stream,
            pid,
            ports,
            name: String::from_utf8_lossy(&name).into_owned(),
        })
    }

    /// maestrod never sends unprompted, so pending bytes mean a stale reply
    fn alive(&mut self) -> bool {
        matches!(shm::pipe_available(&self.stream), Ok(0))
    }

    fn open(&mut self, port: u8) -> io::Result<u32> {
        self.stream.write_all(&proto::open(port))?;
        let mut reply = [0u8; 1];
        self.stream.read_exact(&mut reply)?;
        if reply[0] != proto::OPENED {
            return Err(io::Error::other("maestrod refused the port"));
        }
        let mut id = [0u8; 4];
        self.stream.read_exact(&mut id)?;
        Ok(u32::from_le_bytes(id))
    }
}

pub struct DriverState {
    conn: Mutex<Option<Connection>>,
}

pub(super) fn get_state() -> &'static DriverState {
    static STATE: OnceLock<DriverState> = OnceLock::new();
    STATE.get_or_init(|| DriverState {
        conn: Mutex::new(None),
    })
}

fn utf16_name(name: &str) -> [u16; 32] {
    let mut buf = [0u16; 32];
    for (i, unit) in name.encode_utf16().take(31).enumerate() {
        buf[i] = unit;
    }
    buf
}

impl DriverState {
    fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> io::Result<T>) -> io::Result<T> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if conn.as_mut().is_some_and(|c| !c.alive()) {
            *conn = None;
        }
        if conn.is_none() {
            *conn = Some(Connection::connect()?);
        }
        let result = f(conn.as_mut().unwrap());
        if result.is_err() {
            *conn = None;
        }
        result
    }

    pub fn num_output_devices(&self) -> u32 {
        self.with_conn(|c| Ok(c.ports as u32)).unwrap_or(0)
    }

    pub fn output_caps(&self, device: u32) -> Option<MIDIOUTCAPSW> {
        let name = self
            .with_conn(|c| {
                Ok((device < c.ports as u32).then(|| format!("{} - Port {}", c.name, device + 1)))
            })
            .ok()??;

        Some(MIDIOUTCAPSW {
            wMid: 0,
            wPid: 0,
            vDriverVersion: 0x0100,
            szPname: utf16_name(&name),
            wTechnology: MOD_SWSYNTH as u16,
            wVoices: u16::MAX,
            wNotes: u16::MAX,
            wChannelMask: 0xFFFF,
            dwSupport: 0,
        })
    }

    fn open_ring(&self, port: u8) -> io::Result<Option<Ring>> {
        self.with_conn(|c| {
            if port >= c.ports {
                return Ok(None);
            }
            let id = c.open(port)?;
            let section = Section::open(&shm::ring_name(c.pid, id))?;
            let link = DaemonLink {
                wake: c.wake.clone(),
                daemon: c.daemon.clone(),
            };
            Ok(Some(Ring {
                producer: Producer::new(section, link),
                id,
                pid: c.pid,
            }))
        })
    }

    pub fn open_output(
        &self,
        device: u32,
        desc: &MIDIOPENDESC,
        flags: u32,
    ) -> Result<Box<OutClient>, u32> {
        let Ok(port) = u8::try_from(device) else {
            return Err(MMSYSERR_BADDEVICEID);
        };

        match self.open_ring(port) {
            Ok(Some(ring)) => Ok(Box::new(OutClient {
                ring: ArcSwap::from_pointee(ring),
                port,
                last_reopen: Mutex::new(None),
                callback: desc.dwCallback,
                instance: desc.dwInstance,
                hmidi: desc.hMidi,
                flags,
            })),
            Ok(None) => Err(MMSYSERR_BADDEVICEID),
            Err(err) => {
                log_driver_warn("failed to open the port through maestrod", err);
                Err(MMSYSERR_NODRIVER)
            }
        }
    }

    pub fn close_output(&self, client: &OutClient) {
        let ring = client.ring.load();
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = conn.as_mut().filter(|c| c.pid == ring.pid)
            && c.stream.write_all(&proto::close(ring.id)).is_err()
        {
            *conn = None;
        }
    }
}
