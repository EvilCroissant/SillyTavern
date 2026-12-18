use clap::Parser;

#[derive(Parser)]
#[command(version)]
struct Options {
    #[arg(long, default_value_t = 800)]
    width: u32,
    #[arg(long, default_value_t = 600)]
    height: u32,
    #[arg(last = true)]
    server_args: Vec<std::ffi::OsString>,
}

use std::{
    env,
    error::Error,
    io::{self, BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoop, EventLoopWindowTarget},
    platform::run_return::EventLoopExtRunReturn,
    window::{Window, WindowBuilder},
};
use wry::{WebView, WebViewBuilder};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.0.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn server_executable() -> io::Result<PathBuf> {
    let exe = env::current_exe()?;
    let filename = format!("sillytavern-rebuild{}", env::consts::EXE_SUFFIX);
    let sibling = exe.with_file_name(&filename);
    if sibling.is_file() {
        return Ok(sibling);
    }
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let development = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../target")
        .join(profile)
        .join(filename);
    development.canonicalize().map_err(|_| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "Build the Rust server first or install it at {}",
                sibling.display()
            ),
        )
    })
}

fn launch(options: &Options) -> Result<(Server, String), Box<dyn Error>> {
    let mut command = Command::new(server_executable()?);
    command
        .args(["--desktop", "--global"])
        .args(&options.server_args)
        .stdout(Stdio::piped())
        .stdin(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut server = Server(command.spawn()?);
    let stdout = server.0.stdout.take().expect("piped server stdout");
    let (ready, startup) = mpsc::sync_channel(1);
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(url) = line.strip_prefix("SILLYTAVERN_READY=") {
                let _ = ready.try_send(url.to_owned());
            } else {
                println!("{line}");
            }
        }
    });
    let url = startup
        .recv_timeout(Duration::from_secs(120))
        .map_err(|error| io::Error::other(format!("Server startup failed: {error}")))?;
    Ok((server, url))
}

fn create_window(
    target: &EventLoopWindowTarget<()>,
    options: &Options,
    url: &str,
) -> Result<(WebView, Window), Box<dyn Error>> {
    let window = WindowBuilder::new()
        .with_title("SillyTavern")
        .with_inner_size(LogicalSize::new(options.width, options.height))
        .build(target)?;
    let builder = WebViewBuilder::new().with_url(url);
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().ok_or("Missing GTK container")?)?
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window)?;
    Ok((webview, window))
}

fn main() -> Result<(), Box<dyn Error>> {
    let options = Options::parse();
    let (mut server, url) = launch(&options)?;
    let mut events = EventLoop::new();
    let mut view = Some(create_window(&events, &options, &url)?);
    let mut failure = None;
    events.run_return(|event, target, flow| {
        *flow = ControlFlow::WaitUntil(Instant::now() + Duration::from_secs(2));
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                view.take();
                if !cfg!(target_os = "macos") {
                    *flow = ControlFlow::Exit;
                }
            }
            Event::Reopen { .. } if view.is_none() => match create_window(target, &options, &url) {
                Ok(window) => view = Some(window),
                Err(error) => {
                    failure = Some(error);
                    *flow = ControlFlow::Exit;
                }
            },
            Event::NewEvents(_) => {
                if let Ok(Some(status)) = server.0.try_wait() {
                    if !status.success() {
                        failure = Some(format!("Server exited with {status}").into());
                    }
                    *flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    });
    failure.map_or(Ok(()), Err)
}
