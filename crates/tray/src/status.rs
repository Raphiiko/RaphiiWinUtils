//! What the strip shows, and the threads that keep it current.

use std::{
    io::{Read, Write},
    net::TcpStream,
    os::windows::process::CommandExt,
    process::{Command, Stdio},
    sync::{Arc, Mutex, mpsc::Receiver},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;
use windows::{
    Win32::{
        Devices::{DeviceAndDriverInstallation::*, Properties::DEVPROPTYPE},
        Foundation::DEVPROPKEY,
        System::{
            Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
            Threading::CREATE_NO_WINDOW,
        },
    },
    core::{GUID, HSTRING, w},
};

const MODE_INTERVAL: Duration = Duration::from_secs(2);
const DEVICE_INTERVAL: Duration = Duration::from_secs(10);
const BUSY_INTERVAL: Duration = Duration::from_secs(30);
const DJIMIC_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Device {
    /// The battery's charge; `None` when the device does not report it.
    pub percent: Option<u8>,
    pub charging: bool,
    /// Shown in place of the charge.
    pub note: Option<&'static str>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    pub mode: String,
    pub mic: String,
    pub light_theme: bool,
    pub earbuds: Option<Device>,
    pub lav_mic: Option<Device>,
}

pub struct Sources {
    pub base: String,
    /// The earbuds' Bluetooth name; empty: not shown.
    pub bluetooth: String,
    /// The `djimic` program; empty: the lav mic is not shown.
    pub djimic: String,
    /// Each message asks for the audio mode again right away.
    pub refreshes: Receiver<()>,
}

/// Starts a thread per source. They write into the returned state and call
/// `changed` after each change.
pub fn watch(sources: Sources, changed: impl Fn() + Clone + Send + 'static) -> Arc<Mutex<State>> {
    let state = Arc::new(Mutex::new(State::default()));
    let update = {
        let state = state.clone();
        move |edit: &dyn Fn(&mut State)| {
            let mut state = state.lock().unwrap();
            let before = state.clone();
            edit(&mut state);
            if *state != before {
                changed();
            }
        }
    };

    let Sources {
        base,
        bluetooth,
        djimic,
        refreshes,
    } = sources;
    if !bluetooth.is_empty() {
        let update = update.clone();
        thread::spawn(move || {
            loop {
                let earbuds = bluetooth_battery(&bluetooth);
                update(&|state| state.earbuds = earbuds.clone());
                thread::sleep(DEVICE_INTERVAL);
            }
        });
    }
    if !djimic.is_empty() {
        let update = update.clone();
        thread::spawn(move || {
            loop {
                let mic = read_djimic(&djimic);
                let busy = mic.as_ref().is_some_and(|mic| mic.note.is_some());
                update(&|state| state.lav_mic = mic.clone());
                thread::sleep(if busy { BUSY_INTERVAL } else { DEVICE_INTERVAL });
            }
        });
    }
    thread::spawn(move || {
        loop {
            let (mode, mic) = audio_mode(&base).unwrap_or_default();
            let light_theme = light_theme();
            update(&|state| {
                state.mode.clone_from(&mode);
                state.mic.clone_from(&mic);
                state.light_theme = light_theme;
            });
            // The sender lives as long as the popup, so an error is a timeout.
            let _ = refreshes.recv_timeout(MODE_INTERVAL);
        }
    });
    state
}

/// The names of the active output mode and microphone; `None` when the
/// service does not answer.
fn audio_mode(base: &str) -> Option<(String, String)> {
    let status: Value = serde_json::from_slice(&get(base, "/audio/modes").ok()?).ok()?;
    let name = |list: &str, active: &str| {
        let id = status[active].as_str()?;
        let item = status[list]
            .as_array()?
            .iter()
            .find(|item| item["id"] == id)?;
        Some(item["name"].as_str()?.to_owned())
    };
    Some((
        name("modes", "active").unwrap_or_default(),
        name("mics", "activeMic").unwrap_or_default(),
    ))
}

/// The body of a GET. HTTP/1.0 keeps the server from sending it in chunks.
fn get(base: &str, path: &str) -> std::io::Result<Vec<u8>> {
    let address = base.trim_start_matches("http://").trim_end_matches('/');
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(MODE_INTERVAL))?;
    stream.write_all(format!("GET {path} HTTP/1.0\r\nHost: {address}\r\n\r\n").as_bytes())?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response)?;
    let end = response.windows(4).position(|window| window == b"\r\n\r\n");
    Ok(response.split_off(end.map_or(response.len(), |end| end + 4)))
}

fn light_theme() -> bool {
    let (mut value, mut size) = (0u32, 4u32);
    let read = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    read.is_ok() && value == 1
}

const FRIENDLY_NAME: DEVPROPKEY = key(0xa45c254e_df1c_4efd_8020_67d146a850e0, 14);
const IS_CONNECTED: DEVPROPKEY = key(0x83da6326_97a6_4088_9453_a1923f573b29, 15);
const BATTERY: DEVPROPKEY = key(0x104ea319_6ee2_4701_bd47_8ddbf425bbe5, 2);

const fn key(format: u128, pid: u32) -> DEVPROPKEY {
    DEVPROPKEY {
        fmtid: GUID::from_u128(format),
        pid,
    }
}

/// The battery of the connected Bluetooth device called `name`. Windows
/// keeps the battery on one of the nodes of the device's services, which
/// share the address in their ids.
fn bluetooth_battery(name: &str) -> Option<Device> {
    let ids = bluetooth_ids();
    let device = ids.iter().find(|id| {
        id.starts_with(r"BTHENUM\DEV_")
            && property(id, &FRIENDLY_NAME).is_some_and(|value| utf16(&value) == name)
    })?;
    if property(device, &IS_CONNECTED).is_none_or(|value| value.len() != 1 || value[0] == 0) {
        return None;
    }
    let address = device.split('\\').nth(1)?.strip_prefix("DEV_")?;
    let percent = ids
        .iter()
        .filter(|id| id.contains(address))
        .filter_map(|id| property(id, &BATTERY))
        .find_map(|value| (value.len() == 1).then(|| value[0]));
    Some(Device {
        percent,
        ..Default::default()
    })
}

fn bluetooth_ids() -> Vec<String> {
    let mut length = 0;
    unsafe {
        CM_Get_Device_ID_List_SizeW(&mut length, w!("BTHENUM"), CM_GETIDLIST_FILTER_ENUMERATOR);
        let mut ids = vec![0; length as usize];
        if CM_Get_Device_ID_ListW(w!("BTHENUM"), &mut ids, CM_GETIDLIST_FILTER_ENUMERATOR)
            != CR_SUCCESS
        {
            return Vec::new();
        }
        ids.split(|&unit| unit == 0)
            .filter(|id| !id.is_empty())
            // Ids compare without case, and Windows mixes `Dev_` and `DEV_`.
            .map(|id| String::from_utf16_lossy(id).to_uppercase())
            .collect()
    }
}

fn property(id: &str, key: &DEVPROPKEY) -> Option<Vec<u8>> {
    let (mut node, mut kind, mut size) = (0, DEVPROPTYPE::default(), 1024);
    let mut value = vec![0; size as usize];
    let read = unsafe {
        CM_Locate_DevNodeW(&mut node, &HSTRING::from(id), CM_LOCATE_DEVNODE_PHANTOM) == CR_SUCCESS
            && CM_Get_DevNode_PropertyW(
                node,
                key,
                &mut kind,
                Some(value.as_mut_ptr()),
                &mut size,
                0,
            ) == CR_SUCCESS
    };
    value.truncate(size as usize);
    read.then_some(value)
}

fn utf16(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks()
        .0
        .iter()
        .map(|&unit| u16::from_le_bytes(unit))
        .collect();
    String::from_utf16_lossy(&units)
        .trim_end_matches('\0')
        .to_owned()
}

fn read_djimic(command: &str) -> Option<Device> {
    let mut child = Command::new(command)
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()
        .ok()?;
    let started = Instant::now();
    // ponytail: read only after the exit, as the short status fits in the pipe.
    while child.try_wait().ok()?.is_none() {
        if started.elapsed() > DJIMIC_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output().ok()?;
    parse_djimic(
        output.status.success(),
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
    )
}

/// The first connected transmitter of a `djimic status --json`.
fn parse_djimic(success: bool, stdout: &str, stderr: &str) -> Option<Device> {
    if !success {
        // The DJI app holds the receiver while it is open.
        return stderr
            .contains("connected but not accessible")
            .then_some(Device {
                note: Some("DJI app open"),
                ..Default::default()
            });
    }
    let status: Value = serde_json::from_str(stdout)
        .inspect_err(|error| eprintln!("Unreadable djimic status: {error}"))
        .ok()?;
    if status["connected"] != true {
        return None;
    }
    let transmitter = status["tx"]
        .as_array()?
        .iter()
        .find(|slot| slot.is_object())?;
    Some(Device {
        // A gauge from 1 (full) to 7 (empty).
        percent: transmitter["battery"]
            .as_f64()
            .map(|gauge| ((7.0 - gauge) / 6.0 * 100.0).round_ties_even() as u8),
        charging: transmitter["charging"] == true,
        note: None,
    })
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn reads_the_first_transmitter() {
        let read = |json| parse_djimic(true, json, "");
        assert_eq!(
            read(r#"{"connected":true,"tx":[null,{"battery":1,"charging":true}]}"#),
            Some(Device {
                percent: Some(100),
                charging: true,
                note: None
            })
        );
        assert_eq!(
            read(r#"{"connected":true,"tx":[{"battery":4}]}"#)
                .unwrap()
                .percent,
            Some(50)
        );
        assert_eq!(
            read(r#"{"connected":true,"tx":[{"battery":7}]}"#)
                .unwrap()
                .percent,
            Some(0)
        );
        assert_eq!(
            read(r#"{"connected":true,"tx":[{}]}"#),
            Some(Device::default())
        );
        assert_eq!(read(r#"{"connected":true,"tx":[null,null]}"#), None);
        assert_eq!(read(r#"{"connected":false}"#), None);
        assert_eq!(read("oops"), None);
    }

    #[test]
    fn tells_when_the_dji_app_holds_the_receiver() {
        let failed = |stderr| parse_djimic(false, "", stderr);
        assert_eq!(
            failed("receiver is connected but not accessible")
                .unwrap()
                .note,
            Some("DJI app open")
        );
        assert_eq!(failed("no receiver"), None);
    }

    #[test]
    fn names_the_active_mode_and_microphone() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0; 1024]).unwrap();
            let body =
                r#"{"modes":[{"id":"a","name":"Desk"}],"active":"a","mics":[],"activeMic":"x"}"#;
            write!(stream, "HTTP/1.0 200 OK\r\n\r\n{body}").unwrap();
        });
        assert_eq!(audio_mode(&base), Some(("Desk".into(), String::new())));
        assert_eq!(audio_mode("http://127.0.0.1:1"), None);
    }

    #[test]
    fn a_device_that_is_not_paired_is_not_shown() {
        assert_eq!(bluetooth_battery("no such device"), None);
    }
}
