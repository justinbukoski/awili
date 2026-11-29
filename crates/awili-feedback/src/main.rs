//! `awili-feedback status|drain|purge --store <FOLDER>` — see `--help`.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = awili_feedback::run_cli(
        &args,
        awili_feedback::now_ms(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
    );
    std::process::exit(code);
}
