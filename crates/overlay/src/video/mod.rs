//! The doorbell's live picture, only while the card is up.

mod decoder;
mod flv;

use std::{
    io::{BufRead, BufReader, Write},
    net::TcpStream,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};

use decoder::Decoder;
pub use decoder::{HEIGHT, WIDTH};
use flv::FlvReader;

const RETRY_DELAY: Duration = Duration::from_millis(500);
const READ_TIMEOUT: Duration = Duration::from_secs(3);
/// A picture older than this is not shown as live.
const STALE: Duration = Duration::from_secs(3);

/// Where go2rtc serves the doorbell.
#[derive(Clone)]
pub struct Camera {
    /// `host:port`.
    pub server: String,
    /// Small, with a keyframe every second, so its first picture comes soon.
    pub quick: String,
    /// Large, with a keyframe every five seconds. Replaces the quick stream once it shows.
    pub sharp: String,
}

/// The newest picture of one stream.
#[derive(Clone, Copy, PartialEq)]
pub struct Picture {
    /// Tells textures apart, because Windows reuses handles.
    pub stream: u64,
    /// Shared handle of a texture with a keyed mutex.
    pub handle: usize,
    number: u64,
    at: Instant,
}

#[derive(Default)]
struct Stream {
    stopped: AtomicBool,
    picture: Mutex<Option<Picture>>,
}

impl Stream {
    fn picture(&self) -> Option<Picture> {
        *self.picture.lock().unwrap()
    }
}

/// Both streams, opened together. Dropping it closes them.
pub struct Feed {
    quick: Arc<Stream>,
    sharp: Arc<Stream>,
}

impl Feed {
    pub fn open(camera: &Camera, adapter: Option<u32>) -> Self {
        let open = |name: &str| {
            let stream = Arc::new(Stream::default());
            let (server, name, shared) = (camera.server.clone(), name.to_string(), stream.clone());
            thread::spawn(move || {
                while !shared.stopped.load(Ordering::Relaxed) {
                    if let Err(error) = play(&server, &name, adapter, &shared) {
                        eprintln!("Stream {name} stopped: {error:#}");
                        thread::sleep(RETRY_DELAY);
                    }
                }
            });
            stream
        };
        Self {
            quick: open(&camera.quick),
            sharp: open(&camera.sharp),
        }
    }

    /// The picture to show, or `None` while nothing recent came in.
    pub fn picture(&self) -> Option<Picture> {
        let fresh = |picture: &Picture| picture.at.elapsed() < STALE;
        if let Some(sharp) = self.sharp.picture() {
            self.quick.stopped.store(true, Ordering::Relaxed);
            return Some(sharp).filter(fresh);
        }
        self.quick.picture().filter(fresh)
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        for stream in [&self.quick, &self.sharp] {
            stream.stopped.store(true, Ordering::Relaxed);
        }
    }
}

fn play(server: &str, name: &str, adapter: Option<u32>, stream: &Stream) -> Result<()> {
    // Connecting first lets the socket collect data while the decoder starts.
    let input = request(server, name)?;
    let mut decoder = Decoder::new(adapter)?;
    let mut reader = FlvReader::new(input)?;
    static STREAMS: AtomicU64 = AtomicU64::new(0);
    let id = STREAMS.fetch_add(1, Ordering::Relaxed);
    let mut number = 0;
    while !stream.stopped.load(Ordering::Relaxed) {
        let frame = reader.next_frame()?;
        if decoder.decode(&frame.data, frame.time_ms)? {
            number += 1;
            *stream.picture.lock().unwrap() = Some(Picture {
                stream: id,
                handle: decoder.handle() as usize,
                number,
                at: Instant::now(),
            });
        }
    }
    Ok(())
}

/// HTTP/1.0 keeps the response body free of chunk headers.
fn request(server: &str, name: &str) -> Result<impl BufRead + use<>> {
    let mut socket =
        TcpStream::connect(server).with_context(|| format!("Could not reach {server}"))?;
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(READ_TIMEOUT))?;
    write!(
        socket,
        "GET /api/stream.flv?src={name} HTTP/1.0\r\nHost: {server}\r\n\r\n"
    )?;
    let mut input = BufReader::with_capacity(64 * 1024, socket);
    let mut status = String::new();
    input.read_line(&mut status)?;
    ensure!(
        status.contains(" 200 "),
        "go2rtc answered {}",
        status.trim()
    );
    let mut line = String::new();
    loop {
        line.clear();
        ensure!(input.read_line(&mut line)? > 0, "The response ended early");
        if line.trim().is_empty() {
            return Ok(input);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opens the real doorbell a few times and prints how long the first pictures take.
    #[test]
    #[ignore = "needs the doorbell"]
    fn time_to_first_picture() {
        let camera = Camera {
            server: "192.168.1.222:1984".into(),
            quick: "bedroom_doorbell".into(),
            sharp: "doorbell".into(),
        };
        for _ in 0..6 {
            let start = Instant::now();
            let feed = Feed::open(&camera, None);
            let wait = |stream: &Stream| {
                while stream.picture().is_none() {
                    assert!(start.elapsed() < Duration::from_secs(10), "no picture");
                    thread::sleep(Duration::from_millis(2));
                }
                start.elapsed()
            };
            println!(
                "quick {:?}, sharp {:?}",
                wait(&feed.quick),
                wait(&feed.sharp)
            );
        }
    }
}
