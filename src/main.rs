// Layar: klien mirror Android ringan. Memakai ulang server scrcpy (file `layar-server`) lewat adb.
use openh264::{decoder::Decoder, formats::YUVSource};
use std::{
    io::{Read, Write},
    net::TcpStream,
    path::PathBuf,
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use winit::{
    application::ApplicationHandler,
    dpi::LogicalSize,
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy},
    keyboard::{Key, NamedKey},
    window::{Window, WindowId},
};

const SERVER_VERSION: &str = "5.0.1"; // harus sama dengan versi file layar-server
const REMOTE_JAR: &str = "/data/local/tmp/layar-server.jar";

#[derive(Default)]
struct Shared {
    w: usize,
    h: usize,
    px: Vec<u32>, // 0x00RRGGBB
}

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_default()
}

fn adb_cmd(args: &[&str]) -> Command {
    let local = exe_dir().join(if cfg!(windows) { "adb.exe" } else { "adb" });
    let mut c = Command::new(if local.exists() { local } else { "adb".into() });
    c.args(args);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000); // tanpa jendela console
    c
}

fn adb_out(args: &[&str]) -> Result<String, String> {
    let o = adb_cmd(args).output().map_err(|e| format!("adb tidak bisa dijalankan: {e}"))?;
    if !o.status.success() {
        return Err(format!("adb {:?} gagal: {}", args, String::from_utf8_lossy(&o.stderr)));
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

struct Session {
    control: TcpStream,
    server: Child,
    port: String,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = adb_out(&["forward", "--remove", &format!("tcp:{}", self.port)]);
    }
}

fn start(shared: Arc<Mutex<Shared>>, proxy: EventLoopProxy<()>) -> Result<Session, String> {
    let jar = exe_dir().join("layar-server");
    if !jar.exists() {
        return Err(format!("file {} tidak ditemukan", jar.display()));
    }
    adb_out(&["push", jar.to_str().unwrap(), REMOTE_JAR])?;

    let scid = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos() & 0x7fff_ffff;
    let port = adb_out(&["forward", "tcp:0", &format!("localabstract:scrcpy_{scid:08x}")])?;
    let addr = format!("127.0.0.1:{port}");
    eprintln!("[1] push & forward ok, port {port}");

    let server = adb_cmd(&[
        "shell",
        &format!("CLASSPATH={REMOTE_JAR} app_process / com.genymobile.scrcpy.Server {SERVER_VERSION} scid={scid:08x} audio=false control=true tunnel_forward=true max_size=1280 max_fps=60 video_bit_rate=6000000"),
    ])
    .stdout(Stdio::inherit()) // log server tampil di console untuk diagnosa
    .stderr(Stdio::inherit())
    .spawn()
    .map_err(|e| e.to_string())?;
    let mut sess_guard = (server, port.clone()); // dipakai jika gagal di tengah jalan

    // Server butuh waktu naik; forward menerima koneksi duluan, jadi ulangi sampai byte dummy datang.
    let mut video = None;
    for _ in 0..60 {
        if let Ok(mut s) = TcpStream::connect(&addr) {
            let mut b = [0u8; 1];
            if s.read_exact(&mut b).is_ok() {
                video = Some(s);
                break;
            }
        }
        thread::sleep(Duration::from_millis(150));
    }
    let Some(mut video) = video else {
        let _ = sess_guard.0.kill();
        let _ = adb_out(&["forward", "--remove", &format!("tcp:{}", sess_guard.1)]);
        return Err("server di HP tidak merespons (cek USB debugging & izin)".into());
    };
    eprintln!("[2] video socket tersambung");
    let control = TcpStream::connect(&addr).map_err(|e| e.to_string())?;
    eprintln!("[3] control socket tersambung");
    let _ = control.set_nodelay(true);

    thread::spawn(move || {
        let r = (|| -> std::io::Result<()> {
            let mut meta = [0u8; 64 + 12]; // nama perangkat + codec + lebar + tinggi
            video.read_exact(&mut meta)?;
            eprintln!("[4] meta: nama={:?} codec/ukuran={:02x?}", String::from_utf8_lossy(&meta[..64]).trim_matches('\0'), &meta[64..]);
            let mut dec = Decoder::new().map_err(std::io::Error::other)?;
            let mut hdr = [0u8; 12]; // pts/flags (8) + ukuran (4)
            let mut buf = Vec::new();
            let (mut n_pkt, mut n_err) = (0u32, 0u32);
            loop {
                video.read_exact(&mut hdr)?;
                let n = u32::from_be_bytes(hdr[8..12].try_into().unwrap()) as usize;
                buf.resize(n, 0);
                video.read_exact(&mut buf)?;
                n_pkt += 1;
                if n_pkt <= 3 {
                    eprintln!("[5] paket #{n_pkt}: {n} byte, flag={:02x?}", &hdr[..8]);
                }
                let r = dec.decode(&buf);
                if let Err(e) = &r {
                    if n_err < 5 {
                        n_err += 1;
                        eprintln!("decode error: {e}");
                    }
                }
                if let Ok(Some(yuv)) = r {
                    let (w, h) = yuv.dimensions();
                    let mut rgb = vec![0u8; w * h * 3];
                    yuv.write_rgb8(&mut rgb);
                    if n_pkt < 10 {
                        eprintln!("[6] frame {w}x{h}");
                    }
                    let mut s = shared.lock().unwrap();
                    s.w = w;
                    s.h = h;
                    s.px.clear();
                    s.px.extend(rgb.chunks_exact(3).map(|p| (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32));
                    drop(s);
                    let _ = proxy.send_event(());
                }
            }
        })();
        eprintln!("video berhenti: {r:?}");
    });

    let (server, port) = sess_guard;
    Ok(Session { control, server, port })
}

struct App {
    shared: Arc<Mutex<Shared>>,
    proxy: EventLoopProxy<()>,
    sess: Option<Session>,
    win: Option<Rc<Window>>,
    surf: Option<softbuffer::Surface<Rc<Window>, Rc<Window>>>,
    cursor: (f64, f64),
    down: bool,
    sized: bool,
}

impl App {
    fn send(&mut self, m: &[u8]) {
        if let Some(s) = &mut self.sess {
            let _ = s.control.write_all(m);
        }
    }

    fn touch(&mut self, action: u8) {
        let (fw, fh, ww, wh) = {
            let s = self.shared.lock().unwrap();
            let sz = self.win.as_ref().unwrap().inner_size();
            (s.w, s.h, sz.width.max(1) as f64, sz.height.max(1) as f64)
        };
        if fw == 0 {
            return;
        }
        let x = (self.cursor.0 / ww * fw as f64).clamp(0.0, fw as f64 - 1.0) as i32;
        let y = (self.cursor.1 / wh * fh as f64).clamp(0.0, fh as f64 - 1.0) as i32;
        let mut m = vec![2, action];
        m.extend(u64::MAX.to_be_bytes()); // pointer id mouse
        m.extend(x.to_be_bytes());
        m.extend(y.to_be_bytes());
        m.extend((fw as u16).to_be_bytes());
        m.extend((fh as u16).to_be_bytes());
        m.extend((if action == 1 { 0u16 } else { 0xffff }).to_be_bytes());
        m.extend(1u32.to_be_bytes()); // action button
        m.extend((if action == 1 { 0u32 } else { 1 }).to_be_bytes()); // buttons
        self.send(&m);
    }

    fn key(&mut self, code: u32) {
        for action in [0u8, 1] {
            let mut m = vec![0, action];
            m.extend(code.to_be_bytes());
            m.extend(0u32.to_be_bytes());
            m.extend(0u32.to_be_bytes());
            self.send(&m);
        }
    }
}

impl ApplicationHandler<()> for App {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.win.is_some() {
            return;
        }
        let win = Rc::new(el.create_window(Window::default_attributes().with_title("Layar").with_inner_size(LogicalSize::new(360, 780))).unwrap());
        let ctx = softbuffer::Context::new(win.clone()).unwrap();
        self.surf = Some(softbuffer::Surface::new(&ctx, win.clone()).unwrap());
        self.win = Some(win);
        match start(self.shared.clone(), self.proxy.clone()) {
            Ok(s) => self.sess = Some(s),
            Err(e) => {
                eprintln!("Gagal: {e}");
                el.exit();
            }
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, _: ()) {
        let Some(win) = &self.win else { return };
        if !self.sized {
            let s = self.shared.lock().unwrap();
            if s.w > 0 {
                let k = (820.0 / s.h as f64).min(1.0);
                let _ = win.request_inner_size(LogicalSize::new(s.w as f64 * k, s.h as f64 * k));
                self.sized = true;
            }
        }
        win.request_redraw();
    }

    fn window_event(&mut self, el: &ActiveEventLoop, _: WindowId, ev: WindowEvent) {
        match ev {
            WindowEvent::CloseRequested => {
                self.sess = None; // Drop menghentikan server & forward
                el.exit();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor = (position.x, position.y);
                if self.down {
                    self.touch(2);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => match (button, state) {
                (MouseButton::Left, ElementState::Pressed) => {
                    self.down = true;
                    self.touch(0);
                }
                (MouseButton::Left, ElementState::Released) => {
                    self.down = false;
                    self.touch(1);
                }
                (MouseButton::Right, ElementState::Pressed) => self.key(4), // BACK
                (MouseButton::Middle, ElementState::Pressed) => self.key(3), // HOME
                _ => {}
            },
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed && !event.repeat => match event.logical_key {
                Key::Named(NamedKey::Escape) | Key::Named(NamedKey::Backspace) => self.key(4),
                Key::Character(ref c) if c == "h" => self.key(3),
                Key::Character(ref c) if c == "m" => self.key(187), // APP_SWITCH
                Key::Character(ref c) if c == "p" => self.key(26),  // POWER
                _ => {}
            },
            WindowEvent::RedrawRequested => {
                let (Some(win), Some(surf)) = (&self.win, &mut self.surf) else { return };
                let sz = win.inner_size();
                let (Some(ww), Some(wh)) = (std::num::NonZeroU32::new(sz.width), std::num::NonZeroU32::new(sz.height)) else { return };
                let s = self.shared.lock().unwrap();
                if s.w == 0 || surf.resize(ww, wh).is_err() {
                    return;
                }
                let Ok(mut buf) = surf.buffer_mut() else { return };
                let (ww, wh) = (ww.get() as usize, wh.get() as usize);
                let xmap: Vec<usize> = (0..ww).map(|x| x * s.w / ww).collect();
                for (y, row) in buf.chunks_exact_mut(ww).enumerate() {
                    let src = &s.px[(y * s.h / wh) * s.w..][..s.w];
                    for (d, &sx) in row.iter_mut().zip(&xmap) {
                        *d = src[sx];
                    }
                }
                let _ = buf.present();
            }
            _ => {}
        }
    }
}

fn main() {
    let el = EventLoop::<()>::with_user_event().build().unwrap();
    let mut app = App {
        shared: Arc::default(),
        proxy: el.create_proxy(),
        sess: None,
        win: None,
        surf: None,
        cursor: (0.0, 0.0),
        down: false,
        sized: false,
    };
    el.run_app(&mut app).unwrap();
}
