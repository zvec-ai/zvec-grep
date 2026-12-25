fn main() -> std::process::ExitCode {
    zg_lite::run(std::env::args_os().skip(1))
}
