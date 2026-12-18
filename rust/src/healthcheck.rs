use std::{fs, io};

use crate::{Args, catalog, server_root, startup_config};

pub fn run(args: &Args) -> io::Result<()> {
    let (config_path, data_path) = startup_config::paths(args)?;
    let config = match fs::File::open(&config_path) {
        Ok(file) => serde_yaml::from_reader(file).map_err(io::Error::other)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound && args.config_path.is_none() => {
            serde_yaml::Value::Null
        }
        Err(error) => return Err(error),
    };
    let interval = args
        .heartbeat_interval
        .unwrap_or_else(|| catalog::config_number(&config, "heartbeatInterval", 0.0));
    if interval <= 0.0 || !interval.is_finite() {
        return Ok(());
    }
    let data = startup_config::data_directory(&server_root()?, &config, data_path);
    let heartbeat = data.join("heartbeat.json");
    let modified = fs::metadata(&heartbeat)
        .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", heartbeat.display())))?
        .modified()?;
    let age = modified.elapsed().unwrap_or_default().as_secs_f64();
    if age > interval * 2.0 {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("Last heartbeat was {age:.1} seconds ago"),
        ));
    }
    Ok(())
}
