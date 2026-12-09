//! Le Mans Ultimate telemetry example.

use kerb::{Connection, ReadResult, SimConnection, SimError, lmu::LmuFrame};
use std::io::{self, Write};
use std::time::Duration;

fn main() -> Result<(), SimError> {
    println!("Waiting for Le Mans Ultimate...");
    let mut frame = LmuFrame::new_boxed();

    loop {
        match SimConnection::connect() {
            Ok(Connection::Lmu(conn)) => {
                println!("Connected to LMU");

                loop {
                    match conn.read_frame_into(&mut frame, 100) {
                        ReadResult::Frame(()) => {
                            if let Some(player) = frame.player_telemetry() {
                                print!(
                                    "\r{:.0} rpm  gear {}  Gas {:.0}%  Cars {}",
                                    player.engine_rpm,
                                    player.gear,
                                    player.unfiltered_throttle * 100.0,
                                    frame.vehicles_scoring().len(),
                                );

                                let _ = io::stdout().flush();
                            }
                        }

                        ReadResult::NotReady => continue,

                        ReadResult::Disconnected => {
                            println!("\nDisconnected.");
                            std::thread::sleep(Duration::from_secs(2));

                            break;
                        }
                    }
                }
            }

            Ok(_) => {
                eprintln!("A different sim connected - expected LMU.");

                break Ok(());
            }

            Err(e) => {
                print!("\r{e}");

                let _ = io::stdout().flush();
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}
