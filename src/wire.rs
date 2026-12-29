//! Noise-PSK-protected framed protocol. One frame <= 60 KiB, no custom cryptography.
use crate::model::{Display, Platform, Screen, Side};
use rdev::EventType;
use serde::{Serialize, Deserialize};
use sha2::{Digest, Sha256};
use std::{io::{self, Read, Write}, net::TcpStream, sync::{Arc,Mutex,mpsc::{self,SyncSender,Receiver}}};

pub const PORT: u16 = 24881;
const MAX_FRAME: usize = 60_000;
const NOISE: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";

#[derive(Debug, Serialize, Deserialize)]
pub enum Wire {
    Hello { os: Platform, screen:Screen, displays:Vec<Display> },
    Enter { x:i32,y:i32, side:Side, remote_display:usize },
    /// Receiver confirms that physical cursor placement succeeded.
    EnterAck { accepted:bool },
    Back,
    Input(EventType),
    MoveBy { dx:i32, dy:i32 },
    /// Signed logical-pixel scroll after controller-side WHEEL_DELTA normalization.
    Scroll { dx:i32, dy:i32 },
    /// One explicitly configured target chord (all modifiers and base key).
    Shortcut(crate::input::Chord),
    /// Diagnostic probe for the encrypted LAN transport.
    Ping(u64),
    Pong(u64),
    /// Request the opposite peer's clipboard when pasting locally.
    ClipboardRequest,
    /// Size-bounded binary clipboard transfer: text, RGBA image or file list.
    ClipboardBegin { bytes: u32 },
    ClipboardChunk(#[serde(serialize_with = "crate::clipboard::binary")] Vec<u8>),
    ClipboardEnd,
    /// The peer's native clipboard changed outside the KVM keyboard hook.
    ClipboardChanged,
}

fn frame_write(s:&mut impl Write, bytes:&[u8])->io::Result<()> {
    if bytes.is_empty() || bytes.len()>MAX_FRAME { return Err(io::Error::new(io::ErrorKind::InvalidData,"frame size")); }
    s.write_all(&(bytes.len() as u16).to_be_bytes())?;
    s.write_all(bytes)
}
fn frame_read(s:&mut impl Read)->io::Result<Vec<u8>> {
    let mut h=[0;2]; s.read_exact(&mut h)?;
    let n=u16::from_be_bytes(h) as usize;
    if n==0 || n>MAX_FRAME { return Err(io::Error::new(io::ErrorKind::InvalidData,"invalid frame")); }
    let mut buf=vec![0;n]; s.read_exact(&mut buf)?; Ok(buf)
}

fn err(e: impl std::fmt::Display)->io::Error {io::Error::new(io::ErrorKind::InvalidData,e.to_string())}

/// A LAN convenience code (6-16 ASCII letters/digits), or the legacy
/// 32-hex key. Do not alter the byte-to-PSK derivation: beta.28 and earlier
/// peers with 32-hex keys must keep pairing with this release.
pub fn valid_pairing_secret(secret:&str)->bool{
    (secret.len()==32 && secret.bytes().all(|c|c.is_ascii_hexdigit()))
        || ((6..=16).contains(&secret.len())
            && secret.bytes().all(|c|c.is_ascii_alphanumeric()))
}
fn handshake(s:&mut TcpStream, secret:&str,initiator:bool)->io::Result<snow::TransportState>{
    if !valid_pairing_secret(secret) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput,
            "pairing key must be 6-16 letters/digits or a legacy 32-hex key"));
    }
    s.set_read_timeout(Some(std::time::Duration::from_secs(4)))?;
    s.set_write_timeout(Some(std::time::Duration::from_secs(4)))?;
    let secret=Sha256::digest(secret.to_ascii_lowercase().as_bytes());
    let mut psk=[0_u8;32]; psk.copy_from_slice(&secret);
    let params = NOISE.parse().map_err(err)?;
    let builder=snow::Builder::new(params).psk(0,&psk).map_err(err)?;
    let mut h=if initiator {builder.build_initiator().map_err(err)?}
              else {builder.build_responder().map_err(err)?};
    let mut out=vec![0;MAX_FRAME]; let mut plaintext=vec![0;MAX_FRAME];
    if initiator {
        let n=h.write_message(&[],&mut out).map_err(err)?;
        frame_write(s,&out[..n])?;
        let got=frame_read(s)?;
        h.read_message(&got,&mut plaintext).map_err(err)?;
    } else {
        let got=frame_read(s)?;
        h.read_message(&got,&mut plaintext).map_err(err)?;
        let n=h.write_message(&[],&mut out).map_err(err)?;
        frame_write(s,&out[..n])?;
    }
    let state=h.into_transport_mode().map_err(err)?;
    s.set_read_timeout(None)?; s.set_write_timeout(None)?;
    Ok(state)
}

/// Reader and writer use separate cloned TcpStream handles, sharing Noise sequence state briefly.
/// Hook callbacks only ever enqueue; no socket IO, crypto, or clipboard work on hook thread.
/// Keep the reason a reader/writer exited, for diagnostics on both peers.
fn record_fault(out:&Arc<Mutex<Option<String>>>,text:String) {
    let mut slot=out.lock().unwrap();
    if slot.is_none(){*slot=Some(text);}
}
type Connection=(SyncSender<Wire>,Receiver<Wire>,TcpStream,Arc<Mutex<Option<String>>>);
pub fn connect(mut stream:TcpStream,secret:&str,initiator:bool)->io::Result<Connection>
{
    // A receiver may accept() from a nonblocking TcpListener. On some
    // systems the accepted socket retains O_NONBLOCK. Noise framing below
    // uses read_exact/write_all in background threads and REQUIRES blocking
    // I/O. EAGAIN/WouldBlock is not a peer disconnect.
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    let noise=Arc::new(Mutex::new(handshake(&mut stream,secret,initiator)?));
    let mut writer=stream.try_clone()?;
    let control=stream.try_clone()?;
    let (tx,tx_rx)=mpsc::sync_channel::<Wire>(2048);
    let (rx_tx,rx)=mpsc::sync_channel::<Wire>(2048);
    let fault=Arc::new(Mutex::new(None));
    let cipher=noise.clone();
    let write_fault=fault.clone();
    std::thread::spawn(move || {
        let mut out=vec![0;MAX_FRAME];
        while let Ok(msg)=tx_rx.recv() {
            let payload=match rmp_serde::to_vec(&msg){
                Ok(v)=>v,
                Err(e)=>{record_fault(&write_fault,format!("encode message: {e}"));break;}
            };
            if payload.len()>MAX_FRAME-32 {
                record_fault(&write_fault,format!("outbound message too large: {} bytes",payload.len()));
                break;
            }
            let n=match cipher.lock().unwrap().write_message(&payload,&mut out){
                Ok(n)=>n,
                Err(e)=>{record_fault(&write_fault,format!("encrypt outbound packet: {e}"));break;}
            };
            if let Err(e)=frame_write(&mut writer,&out[..n]){
                record_fault(&write_fault,format!("write encrypted frame: {e}"));
                break;
            }
        }
        let _=writer.shutdown(std::net::Shutdown::Both);
    });
    let read_fault=fault.clone();
    std::thread::spawn(move || {
        let mut plain=vec![0;MAX_FRAME];
        loop {
            let pkt=match frame_read(&mut stream){
                Ok(v)=>v,
                Err(e)=>{
                    record_fault(&read_fault,format!("read encrypted frame: {e}"));
                    break;
                }
            };
            let n=match noise.lock().unwrap().read_message(&pkt,&mut plain){
                Ok(n)=>n,
                Err(e)=>{
                    record_fault(&read_fault,format!("decrypt inbound frame: {e}"));
                    break;
                }
            };
            let msg=match rmp_serde::from_slice::<Wire>(&plain[..n]){
                Ok(v)=>v,
                Err(e)=>{
                    record_fault(&read_fault,format!("decode inbound message: {e}"));
                    break;
                }
            };
            if rx_tx.send(msg).is_err(){break;}
        }
        let _=stream.shutdown(std::net::Shutdown::Both);
    });
    Ok((tx,rx,control,fault))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn frame_size_limits_and_truncated_payloads(){
        let mut bytes=Vec::new();
        for n in [0,MAX_FRAME+1]{
            assert_eq!(frame_write(&mut bytes,&vec![0;n]).unwrap_err().kind(),io::ErrorKind::InvalidData);
            assert!(bytes.is_empty());
            let header=(n as u16).to_be_bytes();
            assert_eq!(frame_read(&mut &header[..]).unwrap_err().kind(),io::ErrorKind::InvalidData);
        }
        let packet=vec![17;MAX_FRAME];
        frame_write(&mut bytes,&packet).unwrap();
        assert_eq!(frame_read(&mut &bytes[..]).unwrap(),packet);
        for len in [0,1,2,bytes.len()-1]{
            assert_eq!(frame_read(&mut &bytes[..len]).unwrap_err().kind(),io::ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn mismatched_pairing_codes_never_establish_a_session(){
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr=listener.local_addr().unwrap();
        let responder=std::thread::spawn(move ||{
            let (socket,_)=listener.accept().unwrap();
            assert!(connect(socket,"abcd1234",false).is_err());
        });
        assert!(connect(TcpStream::connect(addr).unwrap(),"abcd5678",true).is_err());
        responder.join().unwrap();
    }

    // Real TCP + Noise handshake + encrypted Hello/MoveBy/Back in both directions.
    // A compile-only test would miss framing, serialization and transport errors.
    #[test]
    fn encrypted_loopback_roundtrip() {
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr=listener.local_addr().unwrap();
        let responder=std::thread::spawn(move || {
            // Simulate the macOS receiver's nonblocking accept loop.
            let socket=loop {
                match listener.accept(){
                    Ok((socket,_))=>break socket,
                    Err(ref e) if e.kind()==io::ErrorKind::WouldBlock=>{
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(e)=>panic!("accept failed: {e}"),
                }
            };
            // Deliberately make the accepted socket nonblocking to reproduce
            // macOS EAGAIN, regardless of whether this OS inherits the flag.
            socket.set_nonblocking(true).unwrap();
            let (tx,rx,_socket,reason)=connect(socket,"0123456789abcdef0123456789abcdef",false).unwrap();
            tx.send(Wire::Hello{os:Platform::Mac,screen:Screen::new(1440,900),displays:vec![Display{x:0,y:0,w:1440,h:900}]}).unwrap();
            tx.send(Wire::EnterAck{accepted:true}).unwrap();
            match rx.recv_timeout(Duration::from_secs(3)).unwrap(){
                Wire::MoveBy{dx:7,dy:-4}=>{},
                msg=>panic!("unexpected receiver packet: {msg:?}, reason={:?}",reason.lock().unwrap()),
            }
            tx.send(Wire::Back).unwrap();
        });
        let socket=TcpStream::connect(addr).unwrap();
        let (tx,rx,_socket,reason)=connect(socket,"0123456789abcdef0123456789abcdef",true).unwrap();
        match rx.recv_timeout(Duration::from_secs(3)).unwrap(){
            Wire::Hello{os:Platform::Mac,screen,displays}=>{
                assert_eq!(displays.len(),1);
                assert_eq!(screen.w,1440);
                assert_eq!(screen.h,900);
            }
            msg=>panic!("unexpected initial packet: {msg:?}, reason={:?}",reason.lock().unwrap()),
        }
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            Wire::EnterAck{accepted:true}
        ));
        // Both encrypted reader threads must survive a quiet interval.
        // Previously a nonblocking accepted socket died immediately here.
        std::thread::sleep(Duration::from_millis(80));
        tx.send(Wire::MoveBy{dx:7,dy:-4}).unwrap();
        assert!(matches!(rx.recv_timeout(Duration::from_secs(3)).unwrap(),Wire::Back));
        responder.join().unwrap();
    }
}

#[cfg(test)]
mod button_wire_tests {
    use super::*;
    #[test]
    fn mouse_down_up_roundtrip(){
        for event in [
            EventType::ButtonPress(rdev::Button::Left),
            EventType::ButtonRelease(rdev::Button::Left),
            EventType::ButtonPress(rdev::Button::Right),
            EventType::ButtonRelease(rdev::Button::Right),
            EventType::ButtonPress(rdev::Button::Middle),
            EventType::ButtonRelease(rdev::Button::Middle)
        ]{
            let payload=rmp_serde::to_vec(&Wire::Input(event)).unwrap();
            match rmp_serde::from_slice::<Wire>(&payload).unwrap(){
                Wire::Input(decoded)=>assert_eq!(format!("{decoded:?}"),format!("{event:?}")),
                _=>panic!("button input wire event lost")
            }
        }
    }
}

#[cfg(test)]
mod network_probe_tests{
    use super::*;
    #[test] fn ping_pong_serialize(){
        let ping=rmp_serde::to_vec(&Wire::Ping(42)).unwrap();
        let pong=rmp_serde::to_vec(&Wire::Pong(42)).unwrap();
        assert!(matches!(rmp_serde::from_slice::<Wire>(&ping).unwrap(),Wire::Ping(42)));
        assert!(matches!(rmp_serde::from_slice::<Wire>(&pong).unwrap(),Wire::Pong(42)));
    }
}

#[cfg(test)]
mod clipboard_wire_tests {
    use super::*;
    #[test]
    fn encrypted_clipboard_request_and_multichunk_response() {
        use crate::clipboard::{Incoming, CHUNK_SIZE};
        use std::time::Duration;
        let timeout = Duration::from_secs(3);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let data = vec![255; CHUNK_SIZE * 3 + 7];
        let expected = data.clone();
        let responder = std::thread::spawn(move || {
            let (socket, _) = listener.accept().unwrap();
            let (tx, rx, _control, _) = connect(socket, "abcd2345", false).unwrap();
            tx.send(Wire::ClipboardChanged).unwrap();
            assert!(matches!(rx.recv_timeout(timeout).unwrap(), Wire::ClipboardRequest));
            tx.send(Wire::ClipboardBegin { bytes: data.len() as u32 }).unwrap();
            for chunk in data.chunks(CHUNK_SIZE) {
                tx.send(Wire::ClipboardChunk(chunk.to_vec())).unwrap();
            }
            tx.send(Wire::ClipboardEnd).unwrap();
        });
        let (tx, rx, _control, _) = connect(TcpStream::connect(addr).unwrap(), "abcd2345", true).unwrap();
        assert!(matches!(rx.recv_timeout(timeout).unwrap(), Wire::ClipboardChanged));
        tx.send(Wire::ClipboardRequest).unwrap();
        let mut incoming = Incoming::default();
        loop {
            match rx.recv_timeout(timeout).unwrap() {
                Wire::ClipboardBegin { bytes } => incoming.begin(Some(1), bytes),
                Wire::ClipboardChunk(chunk) => incoming.chunk(&chunk),
                Wire::ClipboardEnd => break,
                _ => panic!("unexpected clipboard message"),
            }
        }
        assert_eq!(incoming.finish(), Some((1, expected)));
        responder.join().unwrap();
    }

    #[test]
    fn binary_clipboard_chunks_roundtrip() {
        for message in [Wire::ClipboardRequest, Wire::ClipboardBegin { bytes: 128 },
            Wire::ClipboardChunk(vec![0, 255, 1, 2]), Wire::ClipboardEnd, Wire::ClipboardChanged,
            Wire::Scroll{dx:-2,dy:3}, Wire::Shortcut(crate::input::Chord::parse("Command+Right").unwrap())] {
            let bytes = rmp_serde::to_vec(&message).unwrap();
            let decoded: Wire = rmp_serde::from_slice(&bytes).unwrap();
            assert_eq!(format!("{message:?}"), format!("{decoded:?}"));
        }
    }
}

#[cfg(test)]
mod pairing_code_tests{
    use super::*;
    #[test] fn short_codes_and_legacy_codes_are_accepted(){
        for key in ["ABC234","GHJK2345","abcdefgh12345678",
                    "0123456789abcdef0123456789abcdef"]{
            assert!(valid_pairing_secret(key),"{key}");
        }
        for key in ["","12345","ab-1234","hello world",
                    "1234567890abcdefgh1234","zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"]{
            assert!(!valid_pairing_secret(key),"{key}");
        }
    }
    #[test] fn letter_case_is_ignored_by_noise_psk_derivation(){
        let a=Sha256::digest("ABCD2345".to_ascii_lowercase().as_bytes());
        let b=Sha256::digest("abcd2345".to_ascii_lowercase().as_bytes());
        assert_eq!(a,b);
    }
    #[test] fn encrypted_short_pairing_code_roundtrip(){
        let listener=std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr=listener.local_addr().unwrap();
        let responder=std::thread::spawn(move||{
            let (socket,_)=listener.accept().unwrap();
            let (tx,rx,_,_)=connect(socket,"abcd2345",false).unwrap();
            tx.send(Wire::Hello{os:Platform::Mac,
                screen:Screen::new(1000,700),
                displays:vec![Display{x:0,y:0,w:1000,h:700}]}).unwrap();
            assert!(matches!(rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap(),
                Wire::Ping(7)));
        });
        let (tx,rx,_,_)=connect(TcpStream::connect(addr).unwrap(),"ABCD2345",true).unwrap();
        assert!(matches!(rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap(),
            Wire::Hello{..}));
        tx.send(Wire::Ping(7)).unwrap();
        responder.join().unwrap();
    }
}
