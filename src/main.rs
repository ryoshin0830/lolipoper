#[allow(dead_code)] // `models` is used by the launcher (M4)
mod gateway;
mod store;
mod tui;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn main() {
    match tui::run(&store::config_dir()) {
        Ok(Some(id)) => println!("selected key {id}"),
        Ok(None) => {}
        Err(e) => {
            eprintln!("lolipoper: {e}");
            std::process::exit(1);
        }
    }
}
