use crate::{clipboard,display,input,native_cursor,native_motion, model::{self,Display,Language,Layout,Platform,Screen,Settings}, status::UiStatus, wire::{self,Wire}};
use rdev::{self,EventType,Key};
use std::{collections::{HashSet,VecDeque},net::{Ipv4Addr,TcpListener,TcpStream},sync::{Arc,Mutex,RwLock,atomic::{AtomicBool,AtomicI32,AtomicU32,AtomicU64,Ordering},mpsc::{self,SyncSender}},time::{Duration,Instant,SystemTime,UNIX_EPOCH}};

#[derive(Clone,Copy,PartialEq,Eq,Debug)]
enum Owner { Local, Remote }
#[derive(Debug,PartialEq,Eq)]
enum PasteAction { Native, SendLocalClipboard, RequestRemoteClipboard }
fn paste_action(remote:bool, owner:Owner, enabled:bool)->PasteAction {
    if !enabled {return PasteAction::Native;}
    match (remote,owner){
        (true,Owner::Local)=>PasteAction::SendLocalClipboard,
        (false,Owner::Remote)=>PasteAction::RequestRemoteClipboard,
        _=>PasteAction::Native,
    }
}

fn clipboard_allowed(enabled:bool,ready:bool,active:bool,expected_active:bool)->bool {
    enabled && ready && active==expected_active
}

mod clipboard_sync;
#[cfg(target_os="macos")]
pub(crate) mod spaces;
use clipboard_sync::{ClipboardLink,ClipboardState};

#[derive(Default)]
#[cfg(any(windows,test))]
struct WheelScale {x:f32,y:f32}
#[cfg(any(windows,test))]
impl WheelScale {
    fn scale(&mut self,raw_x:i32,raw_y:i32,gain:f32)->(i32,i32) {
        let gain=if gain.is_finite(){gain.clamp(0.1,16.0)}else{3.0};
        fn axis(raw:i32,gain:f32,frac:&mut f32)->i32 {
            // 1x equals four macOS logical pixels per wheel notch.
            let value=raw.clamp(-2400,2400) as f32 * gain/30.0 + *frac;
            let lines=value.trunc() as i32;
            *frac=value-lines as f32;
            lines
        }
        (axis(raw_x,gain,&mut self.x),axis(raw_y,gain,&mut self.y))
    }
}
#[derive(Default)]
struct MotionScale {x:f32,y:f32}
impl MotionScale{
    fn scale(&mut self,dx:i32,dy:i32,gain:f32)->(i32,i32){
        let gain=if gain.is_finite(){gain.clamp(0.5,4.0)}else{1.6};
        let vx=dx.clamp(-2000,2000) as f32*gain+self.x;
        let vy=dy.clamp(-2000,2000) as f32*gain+self.y;
        let x=vx.trunc() as i32;let y=vy.trunc() as i32;
        self.x=vx-x as f32;self.y=vy-y as f32;
        (x,y)
    }
}
// Normal LAN activity pings every second. Allow transient scheduling stalls,
// system wake and Wi-Fi handover without tearing the session down at 8s.
const HEARTBEAT_TIMEOUT:Duration=Duration::from_secs(30);
// Stop background reconnecting after five consecutive TCP connection refusals.
// At the normal three-second cadence this gives a receiver restart ~15 seconds.
const REFUSED_RECONNECT_LIMIT:u32=5;

fn next_refused_reconnect_count(current:u32,session_was_ready:bool,connection_refused:bool)->u32{
    if session_was_ready || !connection_refused { 0 }
    else { current.saturating_add(1) }
}

// After EnterAck, a controller can start typing without moving the mouse.
// Only return automatically if the new screen has received no user input.
#[derive(Default)]
struct EntryGuard(Option<Instant>);
impl EntryGuard {
    fn begin(&mut self,now:Instant){self.0=Some(now);}
    fn observe(&mut self,msg:&Wire){
        if self.0.is_none(){return;}
        match msg {
            Wire::MoveBy{dx,dy}|Wire::Scroll{dx,dy} if *dx!=0 || *dy!=0 => self.0=None,
            Wire::Input(_)|Wire::Shortcut(_)|Wire::ClipboardBegin{..}|Wire::Back => self.0=None,
            _=>{}
        }
    }
    fn expired(&mut self,now:Instant)->bool{
        if self.0.is_some_and(|t|now.saturating_duration_since(t)>Duration::from_secs(3)){
            self.0=None;
            return true;
        }
        false
    }
}

fn heartbeat_timed_out(last_response:Instant,now:Instant)->bool{
    now.saturating_duration_since(last_response)>=HEARTBEAT_TIMEOUT
}
fn transport_address_lost(socket_ip:std::net::IpAddr,addresses:&[Ipv4Addr])->bool{
    match socket_ip{
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified()=>
            !addresses.contains(&ip),
        _=>false,
    }
}

pub struct Shared {
    is_receiver:AtomicBool,
    pub status:Mutex<UiStatus>,
    pub history:Mutex<VecDeque<String>>,
    fatal_error:Mutex<Option<UiStatus>>,
    pub layout:Mutex<Layout>,
    local_desktop:Mutex<display::Desktop>,
    pub remote_screen:Mutex<Screen>,
    pub remote_displays:Mutex<Vec<Display>>,
    pub local_display_index:std::sync::atomic::AtomicUsize,
    pub remote_display_index:std::sync::atomic::AtomicUsize,
    pub target:Mutex<Platform>,
    pub active:AtomicBool,
    pending_enter:AtomicBool,
    pending_enter_since:Mutex<Option<std::time::Instant>>,
    pub native_motion_packets:std::sync::atomic::AtomicU64,
    pub mouse_down_captured:std::sync::atomic::AtomicU64,
    pub mouse_up_captured:std::sync::atomic::AtomicU64,
    pub mouse_down_received:std::sync::atomic::AtomicU64,
    pub mouse_up_received:std::sync::atomic::AtomicU64,
    pub mouse_injection_failures:std::sync::atomic::AtomicU64,
    pub motion_gain:AtomicU32,
    motion_fraction:Mutex<MotionScale>,
    pub scroll_gain:AtomicU32,
    #[cfg(any(windows,test))]
    scroll_fraction:Mutex<WheelScale>,
    pub wheel_packets:AtomicU64,
    pub side_button_packets:AtomicU64,
    /// Diagnostics only; no keystrokes or private typed content retained.
    pub keyboard_sent:AtomicU64,
    pub keyboard_received:AtomicU64,
    pub keyboard_failed:AtomicU64,
    pub shortcuts_matched:AtomicU64,
    pub shortcuts_injected:AtomicU64,
    pub shortcuts_failed:AtomicU64,
    pub rtt_peak_ms:AtomicU64,
    pub rtt_ms:AtomicU64,
    clock:Instant,
    pub ready:AtomicBool,
    pub started:AtomicBool,
    // Updated only when the OS input hook observes a physical mouse move.
    // The diagnostics page can distinguish a live network from a dead hook.
    pub last_hook_mouse_ms:AtomicU64,
    // Latched for each client_session(), even if a heartbeat failure clears
    // ready before its owning thread sees the failure.
    session_ever_ready:AtomicBool,
    session_id:AtomicU64,
    stop_requested:AtomicBool,
    network_changed:AtomicBool,
    socket:Mutex<Option<TcpStream>>,
    capture_started:AtomicBool,
    native_started:AtomicBool,
    clipboard:Mutex<ClipboardState>,
    pub shortcuts:RwLock<input::ShortcutTable>,
    pub side_buttons_native:AtomicBool,
    pending_dx:AtomicI32,
    pending_dy:AtomicI32,
    entry_local:Mutex<(i32,i32)>,
    out:Mutex<Option<SyncSender<Wire>>>,
}
impl Shared {
    pub fn new(s:&Settings)->Arc<Self>{
        // No CoreGraphics/monitor enumeration here: KvmApp::new runs on
        // the native GUI thread and must be nonblocking with external screens.
        let desktop=display::Desktop::fallback();
        let (w,h)=(desktop.screen().w,desktop.screen().h);
        Arc::new(Self {
            is_receiver:AtomicBool::new(s.role_server),
            status:Mutex::new(UiStatus::Idle),
            history:Mutex::new(VecDeque::with_capacity(32)),fatal_error:Mutex::new(None),
            layout:Mutex::new(s.layout),
            local_desktop:Mutex::new(desktop),
            remote_screen:Mutex::new(Screen::new(1920,1080)),
            remote_displays:Mutex::new(model::single_display(Screen::new(1920,1080))),
            local_display_index:std::sync::atomic::AtomicUsize::new(s.local_display),
            remote_display_index:std::sync::atomic::AtomicUsize::new(s.remote_display),
            target:Mutex::new(Platform::Mac),active:AtomicBool::new(false),
            pending_enter:AtomicBool::new(false),pending_enter_since:Mutex::new(None),
            native_motion_packets:std::sync::atomic::AtomicU64::new(0),
            mouse_down_captured:std::sync::atomic::AtomicU64::new(0),
            mouse_up_captured:std::sync::atomic::AtomicU64::new(0),
            mouse_down_received:std::sync::atomic::AtomicU64::new(0),
            mouse_up_received:std::sync::atomic::AtomicU64::new(0),
            mouse_injection_failures:std::sync::atomic::AtomicU64::new(0),
            motion_gain:AtomicU32::new(s.mouse_speed.to_bits()),
            motion_fraction:Mutex::new(MotionScale::default()),
            scroll_gain:AtomicU32::new(s.scroll_speed.to_bits()),
            #[cfg(any(windows,test))]
            scroll_fraction:Mutex::new(WheelScale::default()),
            wheel_packets:AtomicU64::new(0),side_button_packets:AtomicU64::new(0),
            keyboard_sent:AtomicU64::new(0),keyboard_received:AtomicU64::new(0),
            keyboard_failed:AtomicU64::new(0),
            shortcuts_matched:AtomicU64::new(0),
            shortcuts_injected:AtomicU64::new(0),
            shortcuts_failed:AtomicU64::new(0),
            rtt_ms:AtomicU64::new(u64::MAX),rtt_peak_ms:AtomicU64::new(0),
            clock:Instant::now(),
            ready:AtomicBool::new(false),started:AtomicBool::new(false),
            session_ever_ready:AtomicBool::new(false),session_id:AtomicU64::new(0),
            last_hook_mouse_ms:AtomicU64::new(0),
            capture_started:AtomicBool::new(false),
            stop_requested:AtomicBool::new(false),
            network_changed:AtomicBool::new(false),socket:Mutex::new(None),
            native_started:AtomicBool::new(false),
            clipboard:Mutex::new(ClipboardState::new(s.clipboard)),
            shortcuts:RwLock::new(input::ShortcutTable::compile(&s.shortcut_mappings)),
            side_buttons_native:AtomicBool::new(s.side_buttons_native),
            pending_dx:AtomicI32::new(0), pending_dy:AtomicI32::new(0),
            entry_local:Mutex::new((w/2,h/2)),out:Mutex::new(None),
        })
    }
    pub fn hook_mouse_idle_ms(&self)->Option<u64>{
        let last=self.last_hook_mouse_ms.load(Ordering::Relaxed);
        if last==0 {None}else{
            Some((self.clock.elapsed().as_millis() as u64).saturating_sub(last-1))
        }
    }
    pub fn local_desktop(&self)->display::Desktop{
        self.local_desktop.lock().unwrap().clone()
    }
    pub fn local_screen(&self)->Screen{self.local_desktop.lock().unwrap().screen()}
    pub fn local_displays(&self)->Vec<Display>{
        self.local_desktop.lock().unwrap().displays.clone()
    }
    /// A receiver can refresh while listening but without an active TCP
    /// session; otherwise it would require restarting the whole app.
    /// Never change geometry during an established or authenticating peer
    /// session: the wire Hello and cursor mapping must stay consistent.
    pub fn update_local_desktop(&self,desktop:display::Desktop)->bool{
        let socket=self.socket.lock().unwrap();
        if self.ready.load(Ordering::SeqCst) || self.active.load(Ordering::SeqCst)
            || socket.is_some() || desktop.displays.is_empty(){return false;}
        let (w,h)=(desktop.screen().w,desktop.screen().h);
        native_cursor::set_global_origin(desktop.origin_x,desktop.origin_y);
        *self.local_desktop.lock().unwrap()=desktop;
        *self.entry_local.lock().unwrap()=(w/2,h/2);
        true
    }
    pub fn info(&self,status:UiStatus){
        let millis=SystemTime::now().duration_since(UNIX_EPOCH)
            .unwrap_or_default().as_millis();
        let detail=format!("[{millis}] {}",status.text(Language::En));
        *self.status.lock().unwrap()=status;
        let mut h=self.history.lock().unwrap();
        if h.back()!=Some(&detail) {
            h.push_back(detail);
            if h.len()>32{h.pop_front();}
        }
    }
    fn fatal(&self,status:UiStatus) {
        *self.fatal_error.lock().unwrap()=Some(status.clone());
        self.info(status);
    }
    fn transport_reason(fault:&Arc<Mutex<Option<String>>>) -> String {
        fault.lock().unwrap().clone().unwrap_or_else(||"peer closed the connection".into())
    }
    // Native listeners outlive a connection and may still run after a role switch.
    fn forwarding_input(&self)->bool {
        self.ready.load(Ordering::Relaxed) && !self.is_receiver.load(Ordering::Relaxed)
            && self.active.load(Ordering::Relaxed)
    }
    /// Called by native Windows Raw Input / macOS CGEventTap callbacks.
    /// Synthetic pointer warps no longer contribute to movement; native physical
    /// deltas continue arriving even when the OS pointer is at a screen boundary.
    pub fn add_native_motion(&self,dx:i32,dy:i32) {
        if !self.forwarding_input() { return; }
        self.native_motion_packets.fetch_add(1,Ordering::Relaxed);
        let gain=f32::from_bits(self.motion_gain.load(Ordering::Relaxed));
        let (dx,dy)=self.motion_fraction.lock().unwrap().scale(dx,dy,gain);
        self.pending_dx.fetch_add(dx,Ordering::Relaxed);
        self.pending_dy.fetch_add(dy,Ordering::Relaxed);
    }
    #[cfg(any(windows,test))]
    pub fn add_native_wheel(&self,raw_x:i32,raw_y:i32){
        if !self.forwarding_input(){return;}
        self.wheel_packets.fetch_add(1,Ordering::Relaxed);
        let gain=f32::from_bits(self.scroll_gain.load(Ordering::Relaxed));
        let (dx,dy)=self.scroll_fraction.lock().unwrap().scale(raw_x,raw_y,gain);
        if dx!=0||dy!=0 {self.send(Wire::Scroll{dx,dy});}
    }
    #[cfg(any(windows,test))]
    pub fn add_native_button(&self,button:rdev::Button,pressed:bool){
        if !self.forwarding_input() {return;}
        if matches!(button,rdev::Button::Unknown(3)|rdev::Button::Unknown(4)){
            self.side_button_packets.fetch_add(1,Ordering::Relaxed);
        }
        if pressed {
            self.mouse_down_captured.fetch_add(1,Ordering::Relaxed);
            self.send(Wire::Input(EventType::ButtonPress(button)));
        }else{
            self.mouse_up_captured.fetch_add(1,Ordering::Relaxed);
            self.send(Wire::Input(EventType::ButtonRelease(button)));
        }
    }
    pub fn set_layout_targets(&self,local:usize,remote:usize){
        self.local_display_index.store(local,Ordering::Relaxed);
        self.remote_display_index.store(remote,Ordering::Relaxed);
    }
    pub fn set_mouse_speed(&self,gain:f32){
        self.motion_gain.store(gain.clamp(0.5,4.0).to_bits(),Ordering::Relaxed);
        *self.motion_fraction.lock().unwrap()=MotionScale::default();
    }
    /// Atomically swap the compiled shortcut table after an explicit UI edit.
    /// Read it only on keyboard events; mouse/scroll paths never look it up.
    pub fn set_shortcuts(&self,rows:&[input::ShortcutMapping]){
        *self.shortcuts.write().unwrap()=input::ShortcutTable::compile(rows);
    }
    pub fn set_scroll_speed(&self,gain:f32){
        self.scroll_gain.store(gain.clamp(0.1,16.0).to_bits(),Ordering::Relaxed);
        #[cfg(any(windows,test))]
        {*self.scroll_fraction.lock().unwrap()=WheelScale::default();}
    }
    pub fn native_motion_stopped(&self,error:String){
        self.native_started.store(false,Ordering::SeqCst);
        if self.is_receiver.load(Ordering::SeqCst){return;}
        self.shutdown_peer();
        self.fatal(UiStatus::InputHookFailed(error));
    }
    /// A Wi-Fi switch can leave TCP half-open indefinitely. Close only when
    /// the interface IP used by THIS socket disappeared, not when an unrelated
    /// VPN/secondary interface changes. Runs in the background IP monitor,
    /// even when the GUI is hidden to the tray.
    pub fn disconnect_if_local_ip_lost(&self,addresses:&[Ipv4Addr])->bool{
        if !self.ready.load(Ordering::SeqCst){return false;}
        let lost={
            let socket=self.socket.lock().unwrap();
            socket.as_ref().and_then(|s|s.local_addr().ok())
                .is_some_and(|addr|transport_address_lost(addr.ip(),addresses))
        };
        if !lost{return false;}
        self.network_changed.store(true,Ordering::SeqCst);
        if self.set_active(false) && !self.is_receiver.load(Ordering::SeqCst){
            self.return_cursor();
        }
        self.shutdown_peer();
        self.info(UiStatus::NetworkChanged);
        true
    }
    fn store_socket(&self,sock:&TcpStream)->std::io::Result<()> {
        *self.socket.lock().unwrap()=Some(sock.try_clone()?);
        Ok(())
    }
    fn shutdown_peer(&self) {
        self.set_active(false);
        self.pending_enter.store(false,Ordering::SeqCst);
        *self.pending_enter_since.lock().unwrap()=None;
        self.ready.store(false,Ordering::SeqCst);
        self.clipboard.lock().unwrap().disconnect();
        self.last_hook_mouse_ms.store(0,Ordering::Relaxed);
        self.rtt_ms.store(u64::MAX,Ordering::Relaxed);
        self.rtt_peak_ms.store(0,Ordering::Relaxed);
        if let Some(sock)=self.socket.lock().unwrap().take(){
            let _=sock.shutdown(std::net::Shutdown::Both);
        }
    }
    // The tray has one disconnect action for both roles. Only a receiver
    // keeps listening. A controller must also stop pending reconnects.
    #[cfg(any(target_os="macos",test))]
    pub fn disconnect_session(&self){
        if self.is_receiver.load(Ordering::SeqCst){
            self.disconnect_peer();
        }else{
            self.stop();
        }
    }
    /// User-initiated disconnect; receiver keeps listening for the next client.
    pub fn disconnect_peer(&self){
        self.pending_enter.store(false,Ordering::SeqCst);
        let was_remote=self.set_active(false);
        if was_remote && !self.is_receiver.load(Ordering::SeqCst) { self.return_cursor(); }
        self.shutdown_peer();
        self.info(UiStatus::UserDisconnected);
    }
    /// Stop listening or abort connecting. The worker clears started on exit.
    pub fn stop(&self){
        self.stop_requested.store(true,Ordering::SeqCst);
        self.disconnect_peer();
    }
    fn flush_motion(&self){
        self.enqueue(None);
    }
    fn send(&self,msg:Wire){
        self.enqueue(Some(msg));
    }
    fn enqueue(&self,msg:Option<Wire>){
        // Drain both axes and enqueue the following click/key under the same
        // lock so the periodic motion flush cannot overtake a button event.
        let out=self.out.lock().unwrap();
        let Some(tx)=out.as_ref() else{return;};
        let dx=self.pending_dx.swap(0,Ordering::Relaxed);
        let dy=self.pending_dy.swap(0,Ordering::Relaxed);
        let error=if (dx!=0 || dy!=0) && tx.try_send(Wire::MoveBy{dx,dy}).is_err(){
            UiStatus::MotionOverflow
        }else if msg.is_some_and(|msg|tx.try_send(msg).is_err()){
            UiStatus::QueueOverflow
        }else{return;};
        drop(out);
        // Back cannot be queued reliably either. EOF makes the peer release
        // all held keys/buttons even when the dropped packet was a key-up.
        self.shutdown_peer();
        self.info(error);
    }
    fn return_point(&self)->(i32,i32){
        use model::Side;
        let (x,y)=*self.entry_local.lock().unwrap();
        let desktop=self.local_desktop();
        let Some(d)=desktop.displays.iter().find(|d|d.contains(x,y)) else{
            return model::closest_on_displays(&desktop.displays,x,y);
        };
        match self.layout.lock().unwrap().side {
            Side::Right=>(d.x+d.w-75,y),
            Side::Left=>(d.x+75,y),
            Side::Top=>(x,d.y+75),
            Side::Bottom=>(x,d.y+d.h-75),
        }
    }
    fn return_cursor(&self){
        let (x,y)=self.return_point();
        if let Err(e)=native_cursor::move_to(x,y){self.info(UiStatus::InputHookFailed(e));}
    }
    fn session_ready(&self){
        // Preserve the last counters for troubleshooting until the next session.
        for counter in [&self.native_motion_packets,&self.mouse_down_captured,
            &self.mouse_up_captured,&self.mouse_down_received,&self.mouse_up_received,
            &self.mouse_injection_failures,&self.wheel_packets,&self.side_button_packets,
            &self.keyboard_sent,&self.keyboard_received,&self.keyboard_failed,
            &self.shortcuts_matched,&self.shortcuts_injected,&self.shortcuts_failed] {
            counter.store(0,Ordering::Relaxed);
        }
        self.session_id.fetch_add(1,Ordering::SeqCst);
        self.ready.store(true,Ordering::SeqCst);
    }
    fn close(&self){
        self.set_active(false);
        self.ready.store(false,Ordering::SeqCst);
        self.shutdown_peer();
        self.out.lock().unwrap().take();
        self.pending_dx.store(0,Ordering::Relaxed);
        self.pending_dy.store(0,Ordering::Relaxed);
        *self.motion_fraction.lock().unwrap()=MotionScale::default();
        #[cfg(any(windows,test))]
        {*self.scroll_fraction.lock().unwrap()=WheelScale::default();}
    }
}
fn inject_key(key:Key,down:bool,held:&HashSet<Key>)->Result<(),String>{
    #[cfg(target_os="macos")]
    {crate::native_keyboard::inject(key,down,held)}
    #[cfg(not(target_os="macos"))]
    {
        let _=held;
        // rdev 0.5 has no Windows virtual keys for the right Win or keypad Enter.
        #[cfg(windows)]
        let key=match key {Key::MetaRight=>Key::Unknown(0x5c),Key::KpReturn=>Key::Return,other=>other};
        let event=if down{EventType::KeyPress(key)}else{EventType::KeyRelease(key)};
        rdev::simulate(&event).map_err(|e|format!("Keyboard injection failed: {e:?}"))
    }
}
/// Replay one explicitly configured shortcut without modifying logical
/// held-key state. Temporarily lift existing modifiers, press the target
/// combination, then restore modifiers so the next physical key-up balances.
fn perform_shortcut(chord:input::Chord,held:&HashSet<Key>)->Result<(),String>{
    let mut pressed=held.clone();
    #[cfg(target_os="macos")]
    let keep_ctrl=chord.is_mac_system_control_arrow();
    #[cfg(not(target_os="macos"))]
    let keep_ctrl=false;
    let mut restore=held.iter().copied().filter(|&k|input::is_modifier(k)
        && !(keep_ctrl && matches!(k,Key::ControlLeft|Key::ControlRight))).collect::<Vec<_>>();
    restore.sort_by_key(|k|format!("{k:?}"));
    let mut first_error=None;
    fn capture(result:Result<(),String>,error:&mut Option<String>){
        if let Err(e)=result{if error.is_none(){*error=Some(e);}}
    }
    for &modifier in &restore {
        pressed.remove(&modifier);
        capture(inject_key(modifier,false,&pressed),&mut first_error);
    }
    // A configured macOS Control+Arrow is a SYSTEM shortcut. Posting it
    // with the ordinary session keyboard source works for apps but Dock
    // frequently ignores it; use the HID-state source only for this
    // explicit target, without adding an invisible remapping rule.
    if keep_ctrl{
        #[cfg(target_os="macos")]
        {
            let ctrl_down=pressed.iter().any(|k|matches!(k,Key::ControlLeft|Key::ControlRight));
            capture(crate::native_keyboard::system_control_arrow(chord.key,ctrl_down),&mut first_error);
        }
    }else{
        let target_mods=chord.modifier_keys();
        for &modifier in &target_mods {
            pressed.insert(modifier);
            capture(inject_key(modifier,true,&pressed),&mut first_error);
        }
        capture(inject_key(chord.key,true,&pressed),&mut first_error);
        capture(inject_key(chord.key,false,&pressed),&mut first_error);
        for &modifier in target_mods.iter().rev(){
            pressed.remove(&modifier);
            capture(inject_key(modifier,false,&pressed),&mut first_error);
        }
    }
    for &modifier in &restore {
        pressed.insert(modifier);
        capture(inject_key(modifier,true,&pressed),&mut first_error);
    }
    match first_error{Some(e)=>Err(e),None=>Ok(())}
}
fn run_shortcut(shared:&Shared,chord:input::Chord,pressed:&Mutex<HashSet<Key>>){
    shared.shortcuts_injected.fetch_add(1,Ordering::Relaxed);
    if let Err(e)=perform_shortcut(chord,&pressed.lock().unwrap()){
        shared.shortcuts_failed.fetch_add(1,Ordering::Relaxed);
        shared.info(UiStatus::KeyboardFailed(e));
    }
}
fn release_keys(held:&mut HashSet<Key>){
    // Drop modifiers one-by-one with updated flags; never leave Command stuck.
    for key in held.iter().copied().collect::<Vec<_>>(){
        held.remove(&key);
        let _=inject_key(key,false,held);
    }
}
fn release_remote_input(shared:&Shared,keys:&Mutex<HashSet<Key>>,
    buttons:&mut HashSet<rdev::Button>,mouse:(i32,i32)){
    let mut held=keys.lock().unwrap();
    release_keys(&mut held);
    for b in buttons.drain(){
        if let Err(e)=native_cursor::button_event(b,false,mouse.0,mouse.1,&held){
            shared.mouse_injection_failures.fetch_add(1,Ordering::Relaxed);
            shared.info(UiStatus::InputHookFailed(e));
        }
    }
}
fn paste_hotkey()->Result<(),String>{
    #[cfg(target_os="macos")]
    { crate::native_keyboard::paste() }
    #[cfg(not(target_os="macos"))]
    {
        // The physical Ctrl may still be down. A synthetic Ctrl-up would
        // break the next paste if the user holds Ctrl and taps V twice.
        #[cfg(target_os="windows")]
        let held = {
            #[link(name="user32")]
            extern "system" { fn GetAsyncKeyState(key:i32)->i16; }
            unsafe { GetAsyncKeyState(0x11) < 0 }
        };
        #[cfg(not(target_os="windows"))]
        let held = false;
        let keys=HashSet::new();
        if !held { inject_key(Key::ControlLeft,true,&keys)?; }
        let down=inject_key(Key::KeyV,true,&keys);
        let up=inject_key(Key::KeyV,false,&keys);
        if !held { inject_key(Key::ControlLeft,false,&keys)?; }
        down.and(up)
    }
}

// The receiver keeps listening after a client disconnects. Only one client is
// handled at a time, preserving the existing single-controller design.
pub fn start_server(shared:Arc<Shared>, s:Settings){
    if shared.started.swap(true,Ordering::SeqCst){return;}
    #[cfg(target_os="macos")]
    crate::launch_mark(if crate::native_keyboard::can_post(){"keyboard-post-access-granted"}else{"keyboard-post-access-denied"});
    shared.is_receiver.store(true,Ordering::SeqCst);
    shared.stop_requested.store(false,Ordering::SeqCst);
    shared.network_changed.store(false,Ordering::SeqCst);
    std::thread::spawn(move || {
        let listener=match TcpListener::bind(("0.0.0.0",s.listen_port)) {
            Ok(v)=>v,
            Err(e)=>{
                shared.info(UiStatus::BindFailed(e.to_string()));
                shared.started.store(false,Ordering::SeqCst);
                return;
            }
        };
        if let Err(e)=listener.set_nonblocking(true){
            shared.info(UiStatus::BindFailed(e.to_string()));
            shared.started.store(false,Ordering::SeqCst);
            return;
        }
        // Do NOT use a receiver-side global mouse listener to detect return
        // edges: injected mouse events are seen by the listener as well,
        // producing erroneous "Back" messages and snap-back at x=0.
        // Return via controller F12 or explicit Disconnect instead.
        shared.info(UiStatus::Waiting);
        while !shared.stop_requested.load(Ordering::SeqCst) {
            let (stream,peer)=match listener.accept(){
                Ok(v)=>v,
                Err(e) if e.kind()==std::io::ErrorKind::WouldBlock=>{
                    std::thread::sleep(Duration::from_millis(60));
                    continue;
                }
                Err(e)=>{
                    shared.info(UiStatus::AcceptFailed(e.to_string()));
                    break;
                }
            };
            if shared.stop_requested.load(Ordering::SeqCst){break;}
            // The listener is nonblocking so Stop receiver can release its
            // port. The accepted *connection* must be blocking for the
            // encrypted framed protocol (macOS otherwise returns EAGAIN).
            if let Err(e)=stream.set_nonblocking(false){
                shared.info(UiStatus::AcceptFailed(format!("restore blocking connection: {e}")));
                continue;
            }
            if let Err(e)=shared.store_socket(&stream){
                shared.info(UiStatus::AcceptFailed(e.to_string()));
                continue;
            }
            shared.info(UiStatus::Authenticating(peer.to_string()));
            let (tx,rx,_control,fault)=match wire::connect(stream,&s.secret,false){
                Ok(v)=>v,
                Err(e)=>{
                    shared.shutdown_peer();
                    if shared.stop_requested.load(Ordering::SeqCst){break;}
                    shared.info(UiStatus::PairingFailed(e.to_string()));
                    continue;
                }
            };
            if shared.stop_requested.load(Ordering::SeqCst){
                shared.shutdown_peer();
                break;
            }
            *shared.out.lock().unwrap()=Some(tx.clone());
            shared.info(UiStatus::ConnectedPeer(peer.to_string()));
            let receiver_displays=shared.local_displays();
            let screen=model::desktop_size(&receiver_displays);
            shared.send(Wire::Hello{os:Platform::local(),screen,displays:receiver_displays.clone()});
            let mut mouse=(screen.w/2,screen.h/2);
            let pressed=Arc::new(Mutex::new(HashSet::<Key>::new()));
            let mut buttons=HashSet::<rdev::Button>::new();
            let mut return_display=receiver_displays[0];
            let mut layout=Layout::default();
            let mut clipboard_link=ClipboardLink::start(&shared,tx,Some(pressed.clone()));
            shared.session_ready();
            let mut buffered=None::<Wire>;
            let mut armed_return=false;
            let mut first_motion_seen=false;
            #[cfg(target_os="macos")]
            let mut spaces=spaces::Switches::default();
            let mut entry_guard=EntryGuard::default();
            // Controllers already emit Ping once per second, including
            // beta.19 and earlier. Monitor inbound messages rather than
            // adding new receiver-initiated Pings (old clients ignore them).
            let mut last_received=Instant::now();
            loop {
                if shared.stop_requested.load(Ordering::SeqCst) || !shared.ready.load(Ordering::SeqCst){break;}
                if heartbeat_timed_out(last_received,Instant::now()){
                    shared.info(UiStatus::HeartbeatTimedOut);
                    shared.shutdown_peer();
                    break;
                }
                if shared.active.load(Ordering::Relaxed) && entry_guard.expired(Instant::now()){
                    shared.set_active(false);
                    shared.send(Wire::Back);
                    release_remote_input(&shared,&pressed,&mut buttons,mouse);
                    shared.info(UiStatus::NoInputAfterEntry);
                }
                #[cfg(target_os="macos")]
                if shared.active.load(Ordering::Relaxed) {
                    if let Some(chord)=spaces.take_ready() {
                        run_shortcut(&shared,chord,&pressed);
                    }
                } else {
                    spaces.clear();
                }
                let msg=match buffered.take(){
                    Some(msg)=>msg,
                    None=>match rx.recv_timeout(Duration::from_millis(80)){
                    Ok(msg)=>msg,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout)=>continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected)=>break,
                    }
                };
                if !shared.ready.load(Ordering::SeqCst){break;}
                last_received=Instant::now();
                // Merge only consecutive motion frames. A key/button/clipboard
                // frame is an ordering barrier, so drags keep their semantics.
                let msg=if let Wire::MoveBy{mut dx,mut dy}=msg{
                    for _ in 0..64{
                        match rx.try_recv(){
                            Ok(Wire::MoveBy{dx:x,dy:y})=>{
                                dx=dx.saturating_add(x);
                                dy=dy.saturating_add(y);
                            }
                            Ok(other)=>{buffered=Some(other);break;}
                            Err(_)=>break,
                        }
                    }
                    Wire::MoveBy{dx,dy}
                }else{msg};
                entry_guard.observe(&msg);
                #[cfg(target_os="macos")]
                if spaces.defer(&msg) {continue;}
                match msg {
                    Wire::Enter{x,y,side,remote_display}=>{
                        release_remote_input(&shared,&pressed,&mut buttons,mouse);
                        shared.set_active(false);
                        let Some(&display)=receiver_displays.get(remote_display)
                            .filter(|d|d.contains(x,y)) else {
                            shared.send(Wire::EnterAck{accepted:false});
                            continue;
                        };
                        return_display=display;
                        layout.side=side;
                        mouse=return_display.closest(x,y);
                        // CGWarpMouseCursorPosition moves the *visible* macOS
                        // cursor. Its coordinates must be in logical points.
                        match native_cursor::move_and_notify(mouse.0,mouse.1){
                            Ok(())=>{
                                shared.set_active(true);
                                armed_return=false;
                                first_motion_seen=false;
                                entry_guard.begin(Instant::now());
                                shared.info(UiStatus::RemoteCursorPlaced);
                                shared.send(Wire::EnterAck{accepted:true});
                            }
                            Err(e)=>{
                                shared.set_active(false);
                                shared.info(UiStatus::InputHookFailed(e));
                                shared.send(Wire::EnterAck{accepted:false});
                            }
                        }
                    }
                    Wire::Back=>{
                        shared.set_active(false);
                        release_remote_input(&shared,&pressed,&mut buttons,mouse);
                    }
                    Wire::MoveBy{dx,dy} if shared.active.load(Ordering::Relaxed)=>{
                        if dx==0 && dy==0{continue;}
                        if !first_motion_seen {shared.info(UiStatus::RemoteMouseMoving);}
                        first_motion_seen=true;
                        let candidate=(mouse.0.saturating_add(dx),mouse.1.saturating_add(dy));
                        mouse=model::closest_on_displays(&receiver_displays,candidate.0,candidate.1);
                        // A pressed mouse button requires Cocoa dragged events.
                        // Ordinary MouseMoved / cursor warps only update the
                        // pointer; macOS can defer window movement until mouse-up.
                        let held=if buttons.contains(&rdev::Button::Left){
                            Some(rdev::Button::Left)
                        }else if buttons.contains(&rdev::Button::Right){
                            Some(rdev::Button::Right)
                        }else if buttons.contains(&rdev::Button::Middle){
                            Some(rdev::Button::Middle)
                        }else{None};
                        let moved=if let Some(button)=held{
                            native_cursor::drag_to(mouse.0,mouse.1,button,&pressed.lock().unwrap())
                        }else{native_cursor::move_and_notify(mouse.0,mouse.1)};
                        if let Err(e)=moved{
                            shared.set_active(false);
                            release_remote_input(&shared,&pressed,&mut buttons,mouse);
                            shared.info(UiStatus::InputHookFailed(e));
                            shared.send(Wire::Back);
                            continue;
                        }
                        // Safe edge-return: derived from the *network cursor
                        // model*, never the injected event observer. Require
                        // moving inward first so entry at x=3 cannot return.
                        if !buttons.is_empty(){continue;} // Never return during a drag.
                        let relative=(mouse.0-return_display.x,mouse.1-return_display.y);
                        let size=return_display.screen();
                        if return_display.contains(mouse.0,mouse.1)
                            && !armed_return && layout.inward(relative.0,relative.1,size){
                            armed_return=true;
                        }else if armed_return && return_display.contains(mouse.0,mouse.1)
                            && layout.returning(relative.0,relative.1,size){
                            shared.set_active(false);
                            shared.send(Wire::Back);
                            shared.info(UiStatus::Returned);
                            release_remote_input(&shared,&pressed,&mut buttons,mouse);
                        }
                    }
                    Wire::Shortcut(chord) if shared.active.load(Ordering::Relaxed)=>{
                        run_shortcut(&shared,chord,&pressed);
                    }
                    Wire::Scroll{dx,dy} if shared.active.load(Ordering::Relaxed)=>{
                        if let Err(e)=native_cursor::scroll(dx,dy){
                            shared.mouse_injection_failures.fetch_add(1,Ordering::Relaxed);
                            shared.info(UiStatus::InputHookFailed(e));
                        }
                    }
                    Wire::Input(evt) if shared.active.load(Ordering::Relaxed)=>{
                        match evt {
                            EventType::ButtonPress(b)=>{
                                shared.mouse_down_received.fetch_add(1,Ordering::Relaxed);
                                #[cfg(target_os="macos")]
                                if !shared.side_buttons_native.load(Ordering::Relaxed){
                                    let nav=match b{
                                        rdev::Button::Unknown(3)=>Some(Key::LeftBracket),
                                        rdev::Button::Unknown(4)=>Some(Key::RightBracket),
                                        _=>None,
                                    };
                                    if let Some(key)=nav{
                                        if let Err(e)=crate::native_keyboard::shortcut(key){
                                            shared.mouse_injection_failures.fetch_add(1,Ordering::Relaxed);
                                            shared.info(UiStatus::InputHookFailed(e));
                                        }
                                        continue;
                                    }
                                }
                                match native_cursor::button_event(b,true,mouse.0,mouse.1,&pressed.lock().unwrap()){
                                    Ok(())=>{buttons.insert(b);},
                                    Err(e)=>{
                                        shared.mouse_injection_failures.fetch_add(1,Ordering::Relaxed);
                                        shared.info(UiStatus::InputHookFailed(e));
                                    }
                                }
                            }
                            EventType::ButtonRelease(b)=>{
                                shared.mouse_up_received.fetch_add(1,Ordering::Relaxed);
                                // Navigation-mode side buttons didn't post a down.
                                if !buttons.contains(&b) {continue;}
                                if let Err(e)=native_cursor::button_event(b,false,mouse.0,mouse.1,&pressed.lock().unwrap()){
                                    shared.mouse_injection_failures.fetch_add(1,Ordering::Relaxed);
                                    shared.info(UiStatus::InputHookFailed(e));
                                }
                                buttons.remove(&b);
                            }
                            EventType::KeyPress(k)=>{
                                let mut pressed=pressed.lock().unwrap();
                                let first=shared.keyboard_received.fetch_add(1,Ordering::Relaxed)==0;
                                if first {crate::launch_mark("receiver-keyboard-input-received");}
                                let new=pressed.insert(k);
                                #[cfg(target_os="macos")]
                                if !new && crate::native_keyboard::is_modifier(k){continue;}
                                let _=new;
                                if let Err(e)=inject_key(k,true,&pressed){
                                    if new {pressed.remove(&k);}
                                    if shared.keyboard_failed.fetch_add(1,Ordering::Relaxed)==0 {
                                        crate::launch_mark("receiver-keyboard-post-failed");
                                    }
                                    shared.info(UiStatus::KeyboardFailed(e));
                                } else if first {
                                    crate::launch_mark("receiver-keyboard-post-submitted");
                                }
                            }
                            EventType::KeyRelease(k)=>{
                                let mut pressed=pressed.lock().unwrap();
                                if pressed.remove(&k){
                                    if let Err(e)=inject_key(k,false,&pressed){
                                        shared.keyboard_failed.fetch_add(1,Ordering::Relaxed);
                                        shared.info(UiStatus::KeyboardFailed(e));
                                    }
                                }
                            }
                            EventType::Wheel{delta_x,delta_y}=>{
                                if let Err(e)=native_cursor::scroll(
                                    delta_x.clamp(-50,50) as i32,delta_y.clamp(-50,50) as i32){
                                    shared.info(UiStatus::InputHookFailed(e));
                                }
                            }
                            // Absolute controller coordinates belong to the
                            // other desktop. Only MoveBy drives this cursor.
                            EventType::MouseMove{..}=>{},
                        }
                    }
                    Wire::Ping(tick)=>shared.send(Wire::Pong(tick)),
                    other=>clipboard_link.handle(&shared,other),
                }
            }
            release_remote_input(&shared,&pressed,&mut buttons,mouse);
            let detail=Shared::transport_reason(&fault);
            shared.close();
            if !shared.stop_requested.load(Ordering::SeqCst) {
                shared.info(UiStatus::PeerDisconnected(format!("{peer}: {detail}")));
                shared.info(UiStatus::Waiting);
            }
        }
        shared.close();
        shared.started.store(false,Ordering::SeqCst);
        shared.info(UiStatus::Stopped);
    });
}

pub fn start_client(shared:Arc<Shared>, s:Settings){
    if shared.started.swap(true,Ordering::SeqCst){return;}
    shared.is_receiver.store(false,Ordering::SeqCst);
    shared.stop_requested.store(false,Ordering::SeqCst);
    shared.network_changed.store(false,Ordering::SeqCst);
    *shared.fatal_error.lock().unwrap()=None;
    std::thread::spawn(move ||{
        let mut successfully_connected=false;
        let mut consecutive_refused=0u32;
        loop{
            shared.session_ever_ready.store(false,Ordering::SeqCst);
            shared.network_changed.store(false,Ordering::SeqCst);
            let result=client_session(&shared,s.clone());
            // Return local pointer ownership before each reconnect. The
            // remote peer may have dropped while the cursor was captured.
            if shared.set_active(false){shared.return_cursor();}
            // A timeout/shutdown may have cleared ready before we arrive here.
            let session_was_ready=shared.session_ever_ready.swap(false,Ordering::SeqCst);
            successfully_connected |= session_was_ready;
            consecutive_refused=next_refused_reconnect_count(
                consecutive_refused,
                session_was_ready,
                matches!(&result,Err(UiStatus::ConnectRefused(_))),
            );
            shared.close();
            let fatal=shared.fatal_error.lock().unwrap().take();
            if shared.stop_requested.load(Ordering::SeqCst){
                shared.info(UiStatus::UserDisconnected);
                break;
            }
            if let Some(status)=fatal{
                // Fatal input-hook failures require explicit user action.
                shared.info(status);
                break;
            }
            if !successfully_connected{
                match result{
                    Err(status)=>shared.info(status),
                    Ok(())=>shared.info(UiStatus::Disconnected),
                }
                break;
            }
            // A refusal means the saved address is reachable but nothing is
            // listening there (commonly because the receiver app exited).
            // Allow a short restart window, then stop instead of retrying
            // forever. Successful sessions reset the refusal counter.
            if consecutive_refused>=REFUSED_RECONNECT_LIMIT{
                shared.info(UiStatus::ReconnectStopped(s.address.clone()));
                break;
            }
            // Keep recovering from transient transport/Wi-Fi interruptions.
            // This loop is independent of GUI repaint and survives minimized UI.
            let reason=result.err().unwrap_or(UiStatus::Disconnected);
            shared.info(UiStatus::Reconnecting(Box::new(reason)));
            for _ in 0..30 {
                if shared.stop_requested.load(Ordering::SeqCst){break;}
                std::thread::sleep(Duration::from_millis(100));
            }
            if shared.stop_requested.load(Ordering::SeqCst){
                shared.info(UiStatus::UserDisconnected);
                break;
            }
        }
        shared.started.store(false,Ordering::SeqCst);
    });
}

fn client_session(shared:&Arc<Shared>,s:Settings)->Result<(),UiStatus>{
    use std::net::SocketAddr;
    use std::sync::mpsc::RecvTimeoutError;

    shared.info(UiStatus::Connecting);
    let addr:SocketAddr=s.address.parse().map_err(|_|UiStatus::InvalidAddress)?;
    let stream=TcpStream::connect_timeout(&addr,Duration::from_secs(4))
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::ConnectionRefused=>UiStatus::ConnectRefused(s.address.clone()),
            _=>UiStatus::ConnectFailed(e.to_string()),
        })?;
    shared.store_socket(&stream).map_err(|e|UiStatus::ConnectFailed(e.to_string()))?;
    if shared.stop_requested.load(Ordering::SeqCst){return Err(UiStatus::UserDisconnected);}
    let (tx,rx,_control,fault)=wire::connect(stream,&s.secret,true)
        .map_err(|e|UiStatus::PairingFailed(e.to_string()))?;
    if shared.stop_requested.load(Ordering::SeqCst){return Err(UiStatus::UserDisconnected);}
    *shared.out.lock().unwrap()=Some(tx.clone());
    shared.info(UiStatus::AwaitingInfo);

    // Never leave the UI permanently in "Connecting" if the receiver never
    // sends its Hello packet. No grab hook is installed before this completes.
    match rx.recv_timeout(Duration::from_secs(5)){
        Ok(Wire::Hello{os,screen,displays}) if model::valid_desktop(screen,&displays)=>{
            *shared.target.lock().unwrap()=os;
            *shared.remote_screen.lock().unwrap()=screen;
            *shared.remote_displays.lock().unwrap()=if displays.is_empty(){
                model::single_display(screen)
            }else{displays};
        }
        Err(RecvTimeoutError::Timeout)=>return Err(UiStatus::HandshakeTimedOut),
        Err(RecvTimeoutError::Disconnected)=>return Err(UiStatus::TransportClosed(Shared::transport_reason(&fault))),
        _=>return Err(UiStatus::InvalidHandshake),
    }

    if shared.stop_requested.load(Ordering::SeqCst){return Err(UiStatus::UserDisconnected);}
    shared.info(UiStatus::NativeInputStarting);
    // Install OS-native mouse capture first, before activating the input grab.
    // Keep a single background listener across reconnects.
    if !shared.native_started.swap(true,Ordering::SeqCst){
        if let Err(e)=native_motion::start(shared.clone()){
            shared.native_started.store(false,Ordering::SeqCst);
            return Err(UiStatus::InputHookFailed(e));
        }
    }
    if shared.stop_requested.load(Ordering::SeqCst){return Err(UiStatus::UserDisconnected);}
    let mut clipboard_link=ClipboardLink::start(shared,tx,None);
    shared.session_ready();
    shared.session_ever_ready.store(true,Ordering::SeqCst);
    shared.info(UiStatus::Ready);

    // Install a single long-lived global input grab per process. Reconnects
    // reuse it; spawning a new grab per connection would compete with it.
    if !shared.capture_started.swap(true,Ordering::SeqCst){
        let grab_shared=shared.clone();
        std::thread::spawn(move || capture(grab_shared));
    }

    let motion_shared=shared.clone();
    let session_id=shared.session_id.load(Ordering::SeqCst);
    std::thread::spawn(move ||{
        let mut last_probe=Instant::now()-Duration::from_secs(1);
        let mut last_motion=Instant::now();
        while motion_shared.ready.load(Ordering::SeqCst)
            && motion_shared.session_id.load(Ordering::SeqCst)==session_id {
            if last_probe.elapsed()>=Duration::from_secs(1){
                last_probe=Instant::now();
                motion_shared.send(Wire::Ping(motion_shared.clock.elapsed().as_millis() as u64));
            }
            if motion_shared.active.load(Ordering::Relaxed)
                && last_motion.elapsed()>=Duration::from_millis(8){
                last_motion=Instant::now();
                motion_shared.flush_motion();
            }
            if motion_shared.pending_enter.load(Ordering::Relaxed){
                let timeout=motion_shared.pending_enter_since.lock().unwrap()
                    .is_some_and(|t|t.elapsed()>Duration::from_secs(2));
                if timeout && motion_shared.pending_enter.swap(false,Ordering::SeqCst){
                    *motion_shared.pending_enter_since.lock().unwrap()=None;
                    motion_shared.info(UiStatus::MouseEntryTimedOut);
                    motion_shared.send(Wire::Back);
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });

    let mut last_pong=Instant::now();
    loop {
        if shared.stop_requested.load(Ordering::SeqCst) || !shared.ready.load(Ordering::SeqCst){break;}
        if heartbeat_timed_out(last_pong,Instant::now()){
            return Err(UiStatus::HeartbeatTimedOut);
        }
        let msg=match rx.recv_timeout(Duration::from_millis(250)){
            Ok(msg)=>msg,
            Err(RecvTimeoutError::Timeout)=>continue,
            Err(RecvTimeoutError::Disconnected)=>break,
        };
        if !shared.ready.load(Ordering::SeqCst){break;}
        match msg {
            Wire::Ping(tick)=>shared.send(Wire::Pong(tick)),
            Wire::Pong(tick)=>{
                last_pong=Instant::now();
                let current=shared.clock.elapsed().as_millis() as u64;
                if current>=tick{
                    let rtt=current-tick;
                    shared.rtt_ms.store(rtt,Ordering::Relaxed);
                    shared.rtt_peak_ms.fetch_max(rtt,Ordering::Relaxed);
                }
            }
            Wire::EnterAck{accepted}=>{
                if shared.pending_enter.swap(false,Ordering::SeqCst){
                    *shared.pending_enter_since.lock().unwrap()=None;
                    if accepted {
                        shared.set_active(true);
                        shared.info(UiStatus::Ready);
                    } else {
                        shared.info(UiStatus::MouseEntryRejected);
                    }
                } else if accepted {
                    // Late acknowledgement after timeout / F12: release peer.
                    shared.send(Wire::Back);
                }
            }
            Wire::Back=>{
                shared.pending_enter.store(false,Ordering::SeqCst);
                *shared.pending_enter_since.lock().unwrap()=None;
                shared.set_active(false);
                shared.return_cursor();
                shared.info(UiStatus::Returned);
            }
            other=>clipboard_link.handle(shared,other),
        }
    }
    if shared.stop_requested.load(Ordering::SeqCst){Ok(())}
    else if shared.network_changed.load(Ordering::SeqCst){Err(UiStatus::NetworkChanged)}
    else {Err(UiStatus::TransportClosed(Shared::transport_reason(&fault)))}
}

#[cfg(any(windows,test))]
mod windows_input;

#[derive(Default)]
struct ControllerInput {
    session_id:u64,
    held:HashSet<Key>,
    local_modifiers:HashSet<Key>,
    suppressed:HashSet<Key>,
    // An auto-repeat can change from plain input to a mapped shortcut or
    // vice versa. Every forwarded down still needs its physical release.
    forwarded:HashSet<Key>,
    skip_f12:bool,
}
impl ControllerInput {
    // True means KVM owns this event and the controlling OS must not process it.
    fn route(&mut self,shared:&Shared,me:Platform,et:EventType)->bool{
        if !shared.ready.load(Ordering::SeqCst) || shared.is_receiver.load(Ordering::Relaxed){
            *self=Self::default();
            return false;
        }
        // The persistent hook may have seen no events while disconnected.
        let session_id=shared.session_id.load(Ordering::SeqCst);
        if self.session_id!=session_id {
            *self=Self{session_id,..Self::default()};
        }
        if matches!(&et,EventType::MouseMove{..}){
            shared.last_hook_mouse_ms.store(
                shared.clock.elapsed().as_millis() as u64 + 1,Ordering::Relaxed);
        }
        let remote=shared.active.load(Ordering::Relaxed);
        match et {
            EventType::KeyPress(k)=>{
                if remote {shared.keyboard_sent.fetch_add(1,Ordering::Relaxed);}
                if input::is_modifier(k) && self.held.insert(k) && !remote {
                    self.local_modifiers.insert(k);
                }
                if k==Key::F12 && self.skip_f12 {return true;}
                if k==Key::F12 && (remote || shared.pending_enter.swap(false,Ordering::SeqCst)) {
                    self.skip_f12=true;
                    shared.set_active(false);
                    *shared.pending_enter_since.lock().unwrap()=None;
                    shared.send(Wire::Back);
                    shared.return_cursor();
                    return true;
                }
                // One exact lookup for the complete source chord. There is
                // no modifier-wide fallback and no same-OS remapping.
                let source_chord=input::Chord::from_held(k,&self.held);
                let target=if remote{*shared.target.lock().unwrap()}else{me};
                let mapped=if remote {
                    shared.shortcuts.read().unwrap().find(
                        me,target,k,&self.held)
                }else{None};
                let actual=if remote{mapped.unwrap_or(source_chord)}else{source_chord};
                if actual.is_copy(target){shared.clipboard_copy(remote);}
                if actual.is_paste(target) && shared.clipboard_paste(remote) {
                    self.suppressed.insert(k);
                    return true;
                }
                if let Some(target_chord)=mapped {
                    self.suppressed.insert(k);
                    shared.shortcuts_matched.fetch_add(1,Ordering::Relaxed);
                    shared.send(Wire::Shortcut(target_chord));
                    return true;
                }
            }
            EventType::KeyRelease(k)=>{
                self.held.remove(&k);
                // A modifier pressed locally must also be released locally
                // if the cursor crossed the boundary in between.
                let forwarded=self.forwarded.remove(&k);
                if self.local_modifiers.remove(&k) && remote {
                    shared.send(Wire::Input(EventType::KeyRelease(k)));
                    return false;
                }
                if self.suppressed.remove(&k) && !forwarded {return true;}
                if k==Key::F12 && std::mem::take(&mut self.skip_f12){return true;}
            }
            EventType::Wheel{..} if remote && cfg!(target_os="windows") => {
                // Forwarded by the Windows Raw Input listener at full wheel
                // precision. Suppress duplicate wheel callbacks.
                return true;
            }
            EventType::ButtonPress(_) if remote => {
                // Windows forwards RAWMOUSE button flags instead of duplicating
                // these events. The hook still suppresses local input.
                #[cfg(not(target_os="windows"))]
                {
                    shared.mouse_down_captured.fetch_add(1,Ordering::Relaxed);
                    shared.send(Wire::Input(et));
                }
                return true;
            }
            EventType::ButtonRelease(_) if remote => {
                #[cfg(not(target_os="windows"))]
                {
                    shared.mouse_up_captured.fetch_add(1,Ordering::Relaxed);
                    shared.send(Wire::Input(et));
                }
                return true;
            }
            EventType::MouseMove{x,y}=>{
                if remote {
                    // Raw Input / CGEventTap sends actual device deltas
                    // independently from this absolute-position grab hook.
                    // Suppress local movement while controlling the peer.
                    return true;
                }
                let local=shared.local_desktop();
                let (x,y)=((x as i32).saturating_sub(local.origin_x),
                           (y as i32).saturating_sub(local.origin_y));
                let layout=*shared.layout.lock().unwrap();
                let remote=shared.remote_displays.lock().unwrap();
                let Some((local_idx,remote_idx,layout))=model::resolve_layout(layout,
                    &local.displays,&remote,shared.local_display_index.load(Ordering::Relaxed),
                    shared.remote_display_index.load(Ordering::Relaxed)) else{return false;};
                let entry=model::entering_multi(layout,x,y,
                    &local.displays,&remote,local_idx,remote_idx);
                drop(remote);
                if !shared.pending_enter.load(Ordering::Relaxed){
                    if let Some((rx,ry))=entry{
                        *shared.entry_local.lock().unwrap()=(x,y);
                        shared.pending_enter.store(true,Ordering::SeqCst);
                        *shared.pending_enter_since.lock().unwrap()=Some(std::time::Instant::now());
                        shared.send(Wire::Enter{x:rx,y:ry,side:layout.side,remote_display:remote_idx});
                        return false;
                    }
                }
                return false;
            }
            _=>{}
        }
        if remote {
            // Windows Fn/Globe is not a portable key. Emitting this as a
            // synthetic macOS event can invoke system Dictation.
            if matches!(et,EventType::KeyPress(Key::Function)|EventType::KeyRelease(Key::Function)){
                return true;
            }
            if let EventType::KeyPress(k)=et {self.forwarded.insert(k);}
            shared.send(Wire::Input(et));
            true
        }else{false}
    }
}

fn capture(shared:Arc<Shared>) {
    #[cfg(windows)]
    let result=windows_input::run(shared.clone());
    #[cfg(not(windows))]
    let result={
        let input=std::cell::RefCell::new(ControllerInput::default());
        let target=shared.clone();
        rdev::grab(move |event| {
            if input.borrow_mut().route(&target,Platform::local(),event.event_type) {None} else {Some(event)}
        }).map_err(|e|format!("{e:?}"))
    };
    if let Err(e)=result {
        shared.capture_started.store(false,Ordering::SeqCst);
        if shared.is_receiver.load(Ordering::SeqCst){return;}
        shared.close();
        shared.fatal(UiStatus::InputHookFailed(e));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keyboard_click_and_paste_keep_control_without_motion(){
        let start=Instant::now();
        let mut guard=EntryGuard::default();
        for msg in [
            Wire::Input(EventType::KeyPress(Key::KeyA)),
            Wire::Input(EventType::KeyRelease(Key::KeyA)),
            Wire::Input(EventType::ButtonPress(rdev::Button::Left)),
            Wire::Shortcut(input::Chord::paste(Platform::Mac)),
            Wire::ClipboardBegin{bytes:100},
            Wire::Scroll{dx:0,dy:1},Wire::MoveBy{dx:1,dy:0}
        ]{
            guard.begin(start);
            guard.observe(&msg);
            guard.observe(&Wire::Ping(1));
            assert!(!guard.expired(start+Duration::from_secs(4)),"{msg:?}");
        }
    }
    #[test]
    fn idle_entry_still_returns_once_even_with_heartbeats(){
        let start=Instant::now();
        let mut guard=EntryGuard::default();
        guard.begin(start);
        for msg in [Wire::Ping(1),Wire::MoveBy{dx:0,dy:0},Wire::ClipboardChanged]{
            guard.observe(&msg);
        }
        assert!(!guard.expired(start+Duration::from_secs(2)));
        assert!(guard.expired(start+Duration::from_secs(4)));
        assert!(!guard.expired(start+Duration::from_secs(5)));
    }
    #[test] fn fractional_gain_keeps_subpixel_motion(){
        let mut m=MotionScale::default();
        assert_eq!(m.scale(1,0,0.5),(0,0));
        assert_eq!(m.scale(1,0,0.5),(1,0));
        assert_eq!(m.scale(10,-4,2.0),(20,-8));
        assert_eq!(m.scale(100,-100,4.0),(400,-400));
    }
    #[test] fn precision_wheel_and_direction(){
        let mut s=WheelScale::default();
        assert_eq!(s.scale(0,30,3.0),(0,3));
        assert_eq!(s.scale(0,30,3.0),(0,3));
        assert_eq!(s.scale(-120,120,4.0),(-16,16));
        let mut fine=WheelScale::default();
        assert_eq!(fine.scale(0,120,0.1),(0,0));
        assert_eq!(fine.scale(0,120,0.1),(0,0));
        assert_eq!(fine.scale(0,120,0.1),(0,1));
        let mut single=WheelScale::default();
        assert_eq!(single.scale(0,120,1.0),(0,4));
        assert_eq!(single.scale(0,-120,1.0),(0,-4));
        assert_eq!(single.scale(120,0,1.0),(4,0));
        assert_eq!(single.scale(-120,0,1.0),(-4,0));
        // A direction reversal must not turn a signed delta into a
        // permanently positive scroll, even at the slowest speed.
        let mut slow=WheelScale::default();
        let upward:(i32,i32)=(0..10).map(|_|slow.scale(0,120,0.1))
            .fold((0,0),|(x,y),(a,b)|(x+a,y+b));
        let downward:(i32,i32)=(0..10).map(|_|slow.scale(0,-120,0.1))
            .fold((0,0),|(x,y),(a,b)|(x+a,y+b));
        assert_eq!(upward,(0,4));
        assert_eq!(downward,(0,-4));
    }
    #[test] fn paste_on_demand_routing(){
        assert_eq!(paste_action(true,Owner::Local,true),PasteAction::SendLocalClipboard);
        assert_eq!(paste_action(false,Owner::Remote,true),PasteAction::RequestRemoteClipboard);
        assert_eq!(paste_action(false,Owner::Local,true),PasteAction::Native);
        assert_eq!(paste_action(true,Owner::Remote,true),PasteAction::Native);
        assert_eq!(paste_action(true,Owner::Local,false),PasteAction::Native);
    }
    #[test] fn incoming_clipboard_requires_enabled_ready_and_correct_side(){
        assert!(clipboard_allowed(true,true,false,false));
        assert!(clipboard_allowed(true,true,true,true));
        assert!(!clipboard_allowed(false,true,false,false));
        assert!(!clipboard_allowed(false,true,true,true));
        assert!(!clipboard_allowed(true,false,false,false));
        assert!(!clipboard_allowed(true,true,true,false));
        assert!(!clipboard_allowed(true,true,false,true));
    }
}

#[cfg(test)]
mod session_liveness_tests{
    use super::*;
    #[test]
    fn repeated_refusals_stop_reconnect_but_a_successful_session_resets_count(){
        let mut count=0;
        for attempt in 1..=REFUSED_RECONNECT_LIMIT{
            count=next_refused_reconnect_count(count,false,true);
            assert_eq!(count,attempt);
        }
        assert!(count>=REFUSED_RECONNECT_LIMIT);
        assert_eq!(next_refused_reconnect_count(count,true,false),0);
        assert_eq!(next_refused_reconnect_count(count,false,false),0);
    }
    #[test]
    fn heartbeat_detects_silent_peer_without_waiting_for_tcp_eof(){
        let t=Instant::now();
        assert!(!heartbeat_timed_out(t,t+Duration::from_secs(8)));
        assert!(!heartbeat_timed_out(t,t+Duration::from_secs(29)));
        assert!(heartbeat_timed_out(t,t+Duration::from_secs(30)));
    }
    #[test]
    fn ip_change_closes_only_connection_on_removed_interface(){
        let session_ip=std::net::IpAddr::V4(Ipv4Addr::new(192,168,20,40));
        assert!(!transport_address_lost(session_ip,&[
            Ipv4Addr::new(192,168,20,40),Ipv4Addr::new(10,8,0,1)]));
        // A VPN disappeared, but the session interface survived.
        assert!(!transport_address_lost(session_ip,&[Ipv4Addr::new(192,168,20,40)]));
        // Same process switches from one Wi-Fi LAN to another.
        assert!(transport_address_lost(session_ip,&[Ipv4Addr::new(192,168,50,40)]));
        assert!(transport_address_lost(session_ip,&[]));
        assert!(!transport_address_lost(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST),&[]));
    }
}

#[cfg(test)]
mod regression_tests;
