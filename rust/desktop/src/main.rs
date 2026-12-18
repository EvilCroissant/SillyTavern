use std::{env, io, process::Command};

fn main() -> io::Result<()> {
    let exe = env::current_exe()?;
    let root = exe
        .ancestors()
        .skip(1)
        .find(|dir| dir.join("src/electron/index.js").is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Could not locate src/electron"))?;
    let desktop = root.join("src/electron");
    let dist = desktop.join("node_modules/electron/dist");
    let electron = if cfg!(target_os = "macos") {
        dist.join("Electron.app/Contents/MacOS/Electron")
    } else {
        dist.join(format!("electron{}", env::consts::EXE_SUFFIX))
    };
    let mut command = Command::new(electron);
    command
        .current_dir(root)
        .arg(&desktop)
        .args(env::args_os().skip(1));
    let sibling = exe.with_file_name(format!("sillytavern-rebuild{}", env::consts::EXE_SUFFIX));
    if sibling.is_file() {
        command.env("SILLYTAVERN_DESKTOP_BINARY", sibling);
    }
    let status = command.status()?;
    std::process::exit(status.code().unwrap_or(1));
}
