//! Standalone app-owned pixel probe; never calls the system capture backend.
#[cfg(target_os = "macos")]
#[tokio::main]
async fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: app-pixels PID LOOPBACK_ENDPOINT DEST.png");
        std::process::exit(2);
    }
    let pid = args[1].parse::<i32>().expect("positive target PID");
    match qracer_adapter_macos::observation::capture(
        pid,
        Some(&args[2]),
        None,
        std::time::Duration::from_secs(15),
    )
    .await
    {
        Ok(Some(image)) => {
            std::fs::write(&args[3], &image.png).unwrap();
            println!(
                "{}",
                serde_json::json!({"ok":true,"capture":image.info,"bytes":image.png.len()})
            );
        }
        Ok(None) => {
            println!(
                "{}",
                serde_json::json!({"ok":false,"reason":"pixels_unavailable"})
            );
            std::process::exit(3);
        }
        Err(error) => {
            println!("{}", serde_json::json!({"ok":false,"error":error}));
            std::process::exit(3);
        }
    }
}
#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("the application capture probe is available on macOS");
}
