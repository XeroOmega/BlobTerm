//! BlobTerm: a terminal that treats commands and output as blobs – with sandboxed AI agents.

mod app;
mod colors;
mod keys;
mod raw;
mod render;
mod shell;

const USAGE: &str = "\
usage: blobterm [--shell SHELL] [--cwd DIR] [--clear-history] [--mcp] [--setup-opencode[-windows]] [--version]

Blob-based terminal for AI-sized commands.

  --shell SHELL      shell to run (bash or zsh; default: $SHELL)
  --cwd DIR          starting directory (default: current directory)
  --clear-history    delete the saved command history and exit
  --mcp              run the MCP server for AI agents on stdin/stdout (started by OpenCode)
  --setup-opencode   register BlobTerm's MCP server and a sandbox-only 'blobterm' agent in OpenCode
  --setup-opencode-windows
                     the same for OpenCode on Windows (run inside WSL; OpenCode starts it via wsl.exe)
  --version          show the version and exit";

/// On X11, libxkbcommon and libxkbcommon-x11 must come from the same install:
/// a mismatched pair (e.g. a newer libxkbcommon in /usr/local without its -x11
/// part) crashes every toolkit inside xkb_x11_keymap_new_from_device.
fn check_xkb_pair() {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() || std::env::var_os("DISPLAY").is_none() {
        return;
    }
    fn dir_of(lib: &str, sym: &str) -> Option<std::path::PathBuf> {
        let l = std::ffi::CString::new(lib).ok()?;
        let s = std::ffi::CString::new(sym).ok()?;
        // SAFETY: dlopen/dlsym/dladdr on a C library; the handle is kept open.
        unsafe {
            let h = libc::dlopen(l.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL);
            if h.is_null() {
                return None;
            }
            let f = libc::dlsym(h, s.as_ptr());
            let mut info: libc::Dl_info = std::mem::zeroed();
            if f.is_null() || libc::dladdr(f, &mut info) == 0 || info.dli_fname.is_null() {
                return None;
            }
            let path = std::ffi::CStr::from_ptr(info.dli_fname).to_string_lossy().into_owned();
            std::fs::canonicalize(&path).ok()?.parent().map(|p| p.to_path_buf())
        }
    }
    let (Some(core), Some(x11)) =
        (dir_of("libxkbcommon.so.0", "xkb_context_new"), dir_of("libxkbcommon-x11.so.0", "xkb_x11_keymap_new_from_device"))
    else {
        return;
    };
    if core != x11 {
        eprintln!(
            "blobterm: warning: libxkbcommon comes from {} but libxkbcommon-x11 from {}.\n\
             If they are different versions, X11 apps crash while reading the keymap. Install the matching \
             libxkbcommon-x11 there, or remove the extra libxkbcommon (or start BlobTerm with \
             LD_LIBRARY_PATH={}).",
            core.display(),
            x11.display(),
            x11.display()
        );
    }
}

fn main() {
    let mut shell = None;
    let mut cwd = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
            _ => (a.clone(), None),
        };
        let mut value = |name: &str| {
            inline.clone().or_else(|| args.next()).unwrap_or_else(|| {
                eprintln!("blobterm: {name} needs a value\n{USAGE}");
                std::process::exit(2)
            })
        };
        match flag.as_str() {
            "--mcp" => std::process::exit(blobterm_mcp::main()),
            "--setup-opencode" | "--setup-opencode-windows" => {
                let target = if flag == "--setup-opencode" {
                    Ok((blobterm_mcp::setup::opencode_config_dir(), blobterm_mcp::setup::mcp_command()))
                } else {
                    blobterm_mcp::setup::windows_target()
                };
                let (dir, command) = target.unwrap_or_else(|e| {
                    eprintln!("blobterm: {e}");
                    std::process::exit(1)
                });
                match blobterm_mcp::setup::setup_opencode(&dir, &command) {
                    Ok(lines) => {
                        for l in lines {
                            println!("{l}");
                        }
                        println!("Restart OpenCode, then pick the 'blobterm' agent (Tab) – BlobTerm must be running.");
                        std::process::exit(0)
                    }
                    Err(e) => {
                        eprintln!("blobterm: could not set up OpenCode: {e}");
                        std::process::exit(1)
                    }
                }
            }
            "--clear-history" => {
                let mut store = blobterm_core::history::HistoryStore::new(blobterm_core::history::default_path());
                store.clear();
                match store.error.take() {
                    Some(e) => {
                        eprintln!("blobterm: could not clear {}: {e}", store.path.display());
                        std::process::exit(1)
                    }
                    None => {
                        println!("Cleared {}", store.path.display());
                        std::process::exit(0)
                    }
                }
            }
            "--version" | "-V" => {
                println!("BlobTerm {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return;
            }
            "--shell" => shell = Some(value("--shell")),
            "--cwd" => cwd = Some(value("--cwd")),
            other => {
                eprintln!("blobterm: unknown option {other}\n{USAGE}");
                std::process::exit(2)
            }
        }
    }
    let cwd = cwd
        .or_else(|| std::env::var("BLOBTERM_CWD").ok().filter(|s| !s.is_empty()))
        .map(|c| match c.strip_prefix("~") {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{}{rest}", blobterm_core::history::home_dir().display()),
            _ => c,
        })
        .or_else(|| std::env::current_dir().ok().map(|d| d.to_string_lossy().into_owned()))
        .unwrap_or_else(|| blobterm_core::history::home_dir().to_string_lossy().into_owned());
    let home = || blobterm_core::history::home_dir().to_string_lossy().into_owned();
    let cwd = match std::fs::canonicalize(&cwd) {
        Ok(p) if p.is_dir() => p.to_string_lossy().into_owned(),
        _ => {
            // the shell would start in home anyway: say so, and show the same folder everywhere
            eprintln!("blobterm: {cwd} isn't a folder; starting in your home folder");
            home()
        }
    };
    check_xkb_pair();
    app::install_signal_handlers();
    if let Err(e) = cosmic::app::run::<app::App>(app::settings(), app::Flags { shell, cwd }) {
        eprintln!("blobterm: {e}");
        std::process::exit(1);
    }
}
