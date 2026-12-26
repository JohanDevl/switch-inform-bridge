//! Lab only: run the fake switch of the tests, to try port control with a
//! throwaway controller and no real switch. Password: `fixture`.
//!
//! ```sh
//! cargo run -p switch-inform-netgear-plus --example fake_switch -- 127.0.0.1:8081
//! ```
//!
//! Then set `switch.host = "127.0.0.1:8081"`. Every write is printed.

#[path = "../tests/support/fake_switch.rs"]
mod fake_switch;

use fake_switch::FakeSwitch;

fn main() -> std::io::Result<()> {
    let bind = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:8081".into());
    let sw = FakeSwitch::start(&bind)?;
    println!("fake GS810EMX on http://{}", sw.addr);
    let mut last = String::new();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let s = sw.state();
        let off: Vec<usize> = (1..=s.ports.len()).filter(|n| !s.enabled(*n)).collect();
        let reads = s
            .requests
            .iter()
            .filter(|r| r.ends_with("interface_stats.html"))
            .count();
        let line = format!(
            "disabled ports {off:?}, writes {}, stale tokens {}, login conflicts {}",
            s.writes.len(),
            s.stale_tokens,
            s.login_conflicts
        );
        if line != last {
            println!("{line} (after {reads} reads)");
            last = line;
        }
    }
}
