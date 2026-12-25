//! A scripted PostgreSQL peer that records foreign commands in wire tests.

use crate::mem::mutex::Mutex;
use std::io::{Read, Write};
use std::sync::Arc;

/// The commands the scripted server received, one entry per connection.
pub(crate) type Log = Arc<Mutex<Vec<Vec<String>>>>;

fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![kind];
    out.extend_from_slice(&((payload.len() + 4) as i32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn complete(tag: &str) -> Vec<u8> {
    let mut payload = tag.as_bytes().to_vec();
    payload.push(0);
    frame(b'C', &payload)
}

fn ready(status: u8) -> Vec<u8> {
    frame(b'Z', &[status])
}

fn cstr(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|byte| *byte == 0).unwrap();
    String::from_utf8(bytes[..end].to_vec()).unwrap()
}

/// A RowDescription of one `integer` column named `id`.
fn id_description() -> Vec<u8> {
    let mut description = 1i16.to_be_bytes().to_vec();
    description.extend_from_slice(b"id\0");
    description.extend_from_slice(&[0; 6]);
    description.extend_from_slice(&23i32.to_be_bytes());
    description.extend_from_slice(&4i16.to_be_bytes());
    description.extend_from_slice(&(-1i32).to_be_bytes());
    description.extend_from_slice(&0i16.to_be_bytes());
    frame(b'T', &description)
}

fn id_row(value: i32) -> Vec<u8> {
    let text = value.to_string();
    let mut row = 1i16.to_be_bytes().to_vec();
    row.extend_from_slice(&(text.len() as i32).to_be_bytes());
    row.extend_from_slice(text.as_bytes());
    frame(b'D', &row)
}

/// A RowDescription of one `tid` column named `ctid`.
fn ctid_description() -> Vec<u8> {
    let mut description = 1i16.to_be_bytes().to_vec();
    description.extend_from_slice(b"ctid\0");
    description.extend_from_slice(&[0; 6]);
    description.extend_from_slice(&27i32.to_be_bytes());
    description.extend_from_slice(&6i16.to_be_bytes());
    description.extend_from_slice(&(-1i32).to_be_bytes());
    description.extend_from_slice(&0i16.to_be_bytes());
    frame(b'T', &description)
}

fn ctid_row(value: i32) -> Vec<u8> {
    let text = format!("(0,{value})");
    let mut row = 1i16.to_be_bytes().to_vec();
    row.extend_from_slice(&(text.len() as i32).to_be_bytes());
    row.extend_from_slice(text.as_bytes());
    frame(b'D', &row)
}

/// The reply to one command against a remote table of `rows` integers. A
/// cursor declared over `SELECT ctid` reads row identities instead.
fn respond_to(
    command: &str,
    rows: &mut std::ops::Range<i32>,
    status: &mut u8,
    identities: &mut bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    if command.starts_with("SET ") {
        out.extend(complete("SET"));
    } else if command.starts_with("START TRANSACTION") {
        *status = b'T';
        out.extend(complete("START TRANSACTION"));
    } else if command == "COMMIT TRANSACTION" {
        *status = b'I';
        out.extend(complete("COMMIT"));
    } else if command == "ABORT TRANSACTION" {
        *status = b'I';
        out.extend(complete("ROLLBACK"));
    } else if command.starts_with("DECLARE ") {
        // A grouped remote query returns one group, here valued 42.
        *rows = if command.contains("count(*)") {
            42..43
        } else {
            0..5
        };
        *identities = command.contains("\nSELECT ctid ");
        out.extend(complete("DECLARE CURSOR"));
    } else if let Some(rest) = command.strip_prefix("FETCH ") {
        let size: i32 = rest.split(' ').next().unwrap().parse().unwrap();
        out.extend(if *identities {
            ctid_description()
        } else {
            id_description()
        });
        let mut fetched = 0;
        while fetched < size {
            let Some(value) = rows.next() else { break };
            out.extend(if *identities {
                ctid_row(value + 1)
            } else {
                id_row(value)
            });
            fetched += 1;
        }
        out.extend(complete(&format!("FETCH {fetched}")));
    } else if command.starts_with("CLOSE ") {
        out.extend(complete("CLOSE CURSOR"));
    } else if command.starts_with("INSERT ") {
        let values = command.matches("($").count();
        if command.contains(" RETURNING ") {
            out.extend(id_description());
            out.extend(id_row(7));
        }
        out.extend(complete(&format!("INSERT 0 {values}")));
    } else if command.starts_with("UPDATE ") {
        // A direct UPDATE's RETURNING list of `id` returns the two rows.
        if command.ends_with(" RETURNING id") {
            out.extend(id_description());
            out.extend(id_row(4));
            out.extend(id_row(5));
        }
        out.extend(complete("UPDATE 2"));
    } else if command.starts_with("DELETE ") {
        out.extend(complete(if command.ends_with("ctid = $1") {
            "DELETE 1"
        } else {
            "DELETE 3"
        }));
    } else {
        panic!("unscripted remote command {command:?}");
    }
    out
}

/// Serves connections until the listener's test ends, logging commands.
pub(crate) fn scripted_server() -> (u16, Log) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    let connections = Arc::clone(&log);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let index = {
                let mut log = connections.lock().unwrap();
                log.push(Vec::new());
                log.len() - 1
            };
            let log = Arc::clone(&connections);
            std::thread::spawn(move || {
                let mut length = [0u8; 4];
                stream.read_exact(&mut length).unwrap();
                let mut startup = vec![0u8; i32::from_be_bytes(length) as usize - 4];
                stream.read_exact(&mut startup).unwrap();
                let mut greeting = frame(b'R', &0i32.to_be_bytes());
                let mut key = 4242i32.to_be_bytes().to_vec();
                key.extend_from_slice(&7i32.to_be_bytes());
                greeting.extend(frame(b'K', &key));
                greeting.extend(ready(b'I'));
                stream.write_all(&greeting).unwrap();
                let mut status = b'I';
                let mut rows = 0..0;
                let mut identities = false;
                let mut parsed = String::new();
                loop {
                    let mut head = [0u8; 5];
                    if stream.read_exact(&mut head).is_err() {
                        return;
                    }
                    let mut body =
                        vec![0u8; i32::from_be_bytes(head[1..5].try_into().unwrap()) as usize - 4];
                    stream.read_exact(&mut body).unwrap();
                    let reply = match head[0] {
                        b'Q' => {
                            let command = cstr(&body);
                            log.lock().unwrap()[index].push(command.clone());
                            let mut reply =
                                respond_to(&command, &mut rows, &mut status, &mut identities);
                            reply.extend(ready(status));
                            reply
                        }
                        b'P' => {
                            parsed = cstr(&body[1..]);
                            log.lock().unwrap()[index].push(parsed.clone());
                            frame(b'1', &[])
                        }
                        b'B' => frame(b'2', &[]),
                        b'E' => respond_to(&parsed, &mut rows, &mut status, &mut identities),
                        b'S' => ready(status),
                        b'X' => return,
                        other => panic!("unscripted frontend message {other}"),
                    };
                    stream.write_all(&reply).unwrap();
                }
            });
        }
    });
    (port, log)
}
