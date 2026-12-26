//! The program on its own, for tests. In amux it is part of the server's binary,
//! whose signature is what macOS ties a worker's folder access to.
fn main() {
    std::process::exit(rmux::front::main_if_called().unwrap_or_else(|| {
        rmux::say!("run this as `tmux`");
        2
    }));
}
