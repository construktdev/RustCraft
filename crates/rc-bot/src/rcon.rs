//! Fernsteuerung ueber RCON, damit Messungen auch die Sicht des Servers zeigen.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

pub struct Rcon(TcpStream);

impl Rcon {
    pub fn connect(addr: &str, password: &str) -> io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut rcon = Self(stream);
        rcon.send(1, 3, password)?;
        let (id, _) = rcon.receive()?;
        if id == -1 { Err(io::Error::other("falsches RCON-Passwort")) } else { Ok(rcon) }
    }

    fn send(&mut self, id: i32, kind: i32, text: &str) -> io::Result<()> {
        let mut out = Vec::with_capacity(text.len() + 14);
        out.extend_from_slice(&(text.len() as i32 + 10).to_le_bytes());
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(text.as_bytes());
        out.extend_from_slice(&[0, 0]);
        self.0.write_all(&out)
    }

    fn receive(&mut self) -> io::Result<(i32, String)> {
        let mut head = [0; 4];
        self.0.read_exact(&mut head)?;
        let len = i32::from_le_bytes(head);
        if !(10..=4110).contains(&len) {
            return Err(io::Error::other("ungueltige Laenge"));
        }
        let mut body = vec![0; len as usize];
        self.0.read_exact(&mut body)?;
        let id = i32::from_le_bytes([body[0], body[1], body[2], body[3]]);
        Ok((id, String::from_utf8_lossy(&body[8..body.len() - 2]).into_owned()))
    }

    /// Fuehrt einen Befehl aus. Eine leere Anfrage hinterher markiert das Ende der Antwort.
    pub fn run(&mut self, command: &str) -> io::Result<String> {
        self.send(2, 2, command)?;
        self.send(3, 2, "")?;
        let mut answer = String::new();
        loop {
            match self.receive()? {
                (3, _) => return Ok(answer),
                (_, part) => answer.push_str(&part),
            }
        }
    }
}
