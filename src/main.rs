#[allow(dead_code)] // wired up by the TUI (M3)
mod gateway;
#[allow(dead_code)]
mod store;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn main() {
    println!("lolipoper {}", env!("CARGO_PKG_VERSION"));
}
