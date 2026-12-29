// SPDX-License-Identifier: AGPL-3.0-only
//! Per-user Windows installer and uninstaller for geminilink.

#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const APP_NAME: &str = "geminilink";
const APP_VERSION: &str = "0.1.1";
const APP_PUBLISHER: &str = "ejafee";
const PAYLOAD_FILES: &[&str] = &["geminilink.exe", "LICENSE", "NOTICE.txt"];
const SETUP_EXE_NAME: &str = "geminilink-setup.exe";
const UNINSTALL_REG_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\geminilink";

const EMBEDDED_LICENSE: &[u8] = include_bytes!("../../LICENSE");
const EMBEDDED_NOTICE: &[u8] = include_bytes!("../../NOTICE.txt");
#[cfg(embedded_app_exe)]
const EMBEDDED_APP_EXE: Option<&[u8]> = Some(include_bytes!(env!("GEMINILINK_EMBED_APP_EXE_PATH")));
#[cfg(not(embedded_app_exe))]
const EMBEDDED_APP_EXE: Option<&[u8]> = None;

enum PayloadSource<'a> {
    Embedded {
        app_exe: &'a [u8],
        license: &'a [u8],
        notice: &'a [u8],
    },
    Directory(&'a Path),
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Install,
    Uninstall,
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliOptions {
    action: Action,
    explicit_install: bool,
    dir: Option<PathBuf>,
    source_dir: Option<PathBuf>,
    no_shell: bool,
    purge_data: bool,
    quiet: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            action: Action::Install,
            explicit_install: false,
            dir: None,
            source_dir: None,
            no_shell: false,
            purge_data: false,
            quiet: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallSummary {
    install_dir: PathBuf,
    copied_files: Vec<String>,
    shell_registered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UninstallSummary {
    install_dir: PathBuf,
    removed_files: Vec<String>,
    removed_dir: bool,
    self_delete_scheduled: bool,
    purged_data_dirs: Vec<PathBuf>,
    shell_removed: bool,
}

fn usage_text() -> String {
    format!(
        "{APP_NAME} Setup {APP_VERSION}\n\n\
         Usage: {SETUP_EXE_NAME} [options]\n\n\
         Options:\n\
           --install           Install {APP_NAME} for the current user (default)\n\
           --uninstall         Remove {APP_NAME} for the current user\n\
           --dir <path>        Override the install directory\n\
           --source-dir <path> Optional directory overriding the bundled files\n\
           --no-shell          Skip Start Menu shortcut and Windows Apps registration\n\
           --purge-data        With --uninstall, also remove saved settings and recovery copies\n\
           --quiet             Run without confirmation or status dialogs\n\
           --help              Show this help text\n"
    )
}

fn parse_args<I>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut opts = CliOptions::default();
    let mut saw_install = false;
    let mut saw_uninstall = false;
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--install" => {
                if saw_uninstall {
                    return Err("Cannot combine --install and --uninstall.".to_string());
                }
                saw_install = true;
                opts.explicit_install = true;
                opts.action = Action::Install;
            }
            "--uninstall" => {
                if saw_install {
                    return Err("Cannot combine --install and --uninstall.".to_string());
                }
                saw_uninstall = true;
                opts.action = Action::Uninstall;
            }
            "--dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "Missing path after --dir.".to_string())?;
                if value.is_empty() {
                    return Err("Path after --dir cannot be empty.".to_string());
                }
                opts.dir = Some(PathBuf::from(value));
            }
            "--source-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "Missing path after --source-dir.".to_string())?;
                if value.is_empty() {
                    return Err("Path after --source-dir cannot be empty.".to_string());
                }
                opts.source_dir = Some(PathBuf::from(value));
            }
            "--no-shell" => {
                opts.no_shell = true;
            }
            "--purge-data" => {
                opts.purge_data = true;
            }
            "--quiet" => {
                opts.quiet = true;
            }
            "--help" | "-h" => {
                opts.action = Action::Help;
                return Ok(opts);
            }
            other => {
                return Err(format!("Unknown option: {other}"));
            }
        }
    }

    if opts.purge_data && opts.action != Action::Uninstall {
        return Err("--purge-data can only be used with --uninstall.".to_string());
    }

    Ok(opts)
}

fn default_install_dir() -> Result<PathBuf, String> {
    let local = env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "LOCALAPPDATA is not set.".to_string())?;
    Ok(PathBuf::from(local).join("Programs").join(APP_NAME))
}

fn default_source_dir() -> Result<PathBuf, String> {
    let exe = env::current_exe().map_err(|e| format!("Failed to locate setup executable: {e}"))?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "Setup executable has no parent directory.".to_string())
}

fn default_shortcut_path() -> Result<PathBuf, String> {
    let appdata = env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| "APPDATA is not set.".to_string())?;
    Ok(PathBuf::from(appdata)
        .join("Microsoft")
        .join("Windows")
        .join("Start Menu")
        .join("Programs")
        .join(format!("{APP_NAME}.lnk")))
}

fn default_user_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(appdata) = env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(appdata).join(APP_NAME));
    }
    if let Some(local) = env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(local).join(APP_NAME).join("recovery"));
    }
    dirs
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let resolved = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let text = resolved.to_string_lossy().replace('/', "\\");
        let stripped = text.strip_prefix(r"\\?\").unwrap_or(&text);
        if cfg!(windows) {
            stripped.to_ascii_lowercase()
        } else {
            stripped.to_string()
        }
    };
    norm(a) == norm(b)
}

fn format_uninstall_command(install_dir: &Path) -> String {
    let setup_path = install_dir.join(SETUP_EXE_NAME);
    format!(
        "\"{}\" --uninstall --dir \"{}\"",
        setup_path.display(),
        install_dir.display()
    )
}

fn install_into(
    payload: PayloadSource<'_>,
    install_dir: &Path,
    current_setup_exe: Option<&Path>,
) -> Result<Vec<String>, String> {
    if let PayloadSource::Directory(source_dir) = payload {
        if !source_dir.is_dir() {
            return Err(format!(
                "Source directory does not exist: {}",
                source_dir.display()
            ));
        }

        for name in PAYLOAD_FILES {
            let src = source_dir.join(name);
            if !src.is_file() {
                return Err(format!("Missing required file: {}", src.display()));
            }
        }
    }

    fs::create_dir_all(install_dir).map_err(|e| {
        format!(
            "Failed to create install directory '{}': {e}",
            install_dir.display()
        )
    })?;

    let mut copied = Vec::new();
    match payload {
        PayloadSource::Embedded {
            app_exe,
            license,
            notice,
        } => {
            for (name, bytes) in [
                ("geminilink.exe", app_exe),
                ("LICENSE", license),
                ("NOTICE.txt", notice),
            ] {
                let dst = install_dir.join(name);
                fs::write(&dst, bytes)
                    .map_err(|e| format!("Failed to write '{}': {e}", dst.display()))?;
                copied.push(name.to_string());
            }
        }
        PayloadSource::Directory(source_dir) => {
            for name in PAYLOAD_FILES {
                let src = source_dir.join(name);
                let dst = install_dir.join(name);
                if !paths_refer_to_same_file(&src, &dst) {
                    fs::copy(&src, &dst).map_err(|e| {
                        format!(
                            "Failed to copy '{}' to '{}': {e}",
                            src.display(),
                            dst.display()
                        )
                    })?;
                }
                copied.push((*name).to_string());
            }
        }
    }

    if let Some(setup_src) = current_setup_exe {
        if setup_src.is_file() {
            let setup_dst = install_dir.join(SETUP_EXE_NAME);
            if !paths_refer_to_same_file(setup_src, &setup_dst) {
                fs::copy(setup_src, &setup_dst).map_err(|e| {
                    format!(
                        "Failed to copy installer '{}' to '{}': {e}",
                        setup_src.display(),
                        setup_dst.display()
                    )
                })?;
            }
            copied.push(SETUP_EXE_NAME.to_string());
        }
    }

    Ok(copied)
}

fn uninstall_from(
    install_dir: &Path,
    current_setup_exe: Option<&Path>,
    purge_data: bool,
    data_dirs: &[PathBuf],
) -> Result<UninstallSummary, String> {
    let mut removed_files = Vec::new();
    let mut self_delete_scheduled = false;

    for name in PAYLOAD_FILES.iter().chain(std::iter::once(&SETUP_EXE_NAME)) {
        let target = install_dir.join(name);
        if !target.exists() {
            continue;
        }
        if *name == SETUP_EXE_NAME
            && current_setup_exe.is_some_and(|exe| paths_refer_to_same_file(exe, &target))
        {
            self_delete_scheduled = schedule_self_delete(&target, install_dir)?;
            continue;
        }
        fs::remove_file(&target)
            .map_err(|e| format!("Failed to remove '{}': {e}", target.display()))?;
        removed_files.push((*name).to_string());
    }

    let mut removed_dir = false;
    if install_dir.is_dir() && !self_delete_scheduled && fs::remove_dir(install_dir).is_ok() {
        removed_dir = true;
    }

    let mut purged_data_dirs = Vec::new();
    if purge_data {
        for dir in data_dirs {
            if dir.exists() {
                fs::remove_dir_all(dir).map_err(|e| {
                    format!("Failed to remove data directory '{}': {e}", dir.display())
                })?;
                purged_data_dirs.push(dir.clone());
                if dir.file_name().is_some_and(|n| n == "recovery") {
                    if let Some(parent) = dir.parent() {
                        if parent.file_name().is_some_and(|n| n == APP_NAME) {
                            let _ = fs::remove_dir(parent);
                        }
                    }
                }
            }
        }
    }

    Ok(UninstallSummary {
        install_dir: install_dir.to_path_buf(),
        removed_files,
        removed_dir,
        self_delete_scheduled,
        purged_data_dirs,
        shell_removed: false,
    })
}

#[cfg(windows)]
fn schedule_self_delete(setup_exe: &Path, install_dir: &Path) -> Result<bool, String> {
    use std::os::windows::process::CommandExt;

    // Pass paths through environment variables and run from temp dir so neither quoting
    // nor an open working-directory handle blocks cleanup.
    let script = "Start-Sleep -Seconds 2; \
                  Remove-Item -LiteralPath $env:GEMINILINK_SELF_EXE -Force -ErrorAction SilentlyContinue; \
                  if (Test-Path -LiteralPath $env:GEMINILINK_SELF_DIR) { \
                      if (@(Get-ChildItem -LiteralPath $env:GEMINILINK_SELF_DIR -Force).Count -eq 0) { \
                          Remove-Item -LiteralPath $env:GEMINILINK_SELF_DIR -Force -ErrorAction SilentlyContinue \
                      } \
                  }";

    let status = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .current_dir(env::temp_dir())
        .env("GEMINILINK_SELF_EXE", setup_exe)
        .env("GEMINILINK_SELF_DIR", install_dir)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();

    match status {
        Ok(_) => Ok(true),
        Err(e) => Err(format!(
            "Failed to schedule removal of '{}': {e}",
            setup_exe.display()
        )),
    }
}

#[cfg(not(windows))]
fn schedule_self_delete(_setup_exe: &Path, _install_dir: &Path) -> Result<bool, String> {
    Ok(false)
}

#[cfg(windows)]
fn create_start_menu_shortcut(install_dir: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;

    let shortcut_path = default_shortcut_path()?;
    if let Some(parent) = shortcut_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            format!(
                "Failed to create Start Menu folder '{}': {e}",
                parent.display()
            )
        })?;
    }
    let target_exe = install_dir.join("geminilink.exe");
    let icon_location = format!("{},0", target_exe.display());

    let script = "$w = New-Object -ComObject WScript.Shell; \
                  $s = $w.CreateShortcut($env:GEMINILINK_SHORTCUT_PATH); \
                  $s.TargetPath = $env:GEMINILINK_TARGET_EXE; \
                  $s.WorkingDirectory = $env:GEMINILINK_WORK_DIR; \
                  $s.IconLocation = $env:GEMINILINK_ICON_LOCATION; \
                  $s.Description = 'geminilink local MCP bridge for Gemini'; \
                  $s.Save()";

    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            script,
        ])
        .env("GEMINILINK_SHORTCUT_PATH", &shortcut_path)
        .env("GEMINILINK_TARGET_EXE", &target_exe)
        .env("GEMINILINK_WORK_DIR", install_dir)
        .env("GEMINILINK_ICON_LOCATION", &icon_location)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("Failed to run PowerShell for shortcut creation: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Failed to create Start Menu shortcut: {}",
            stderr.trim()
        ));
    }

    Ok(())
}

#[cfg(not(windows))]
fn create_start_menu_shortcut(_install_dir: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn remove_start_menu_shortcut() -> Result<(), String> {
    let shortcut_path = default_shortcut_path()?;
    if shortcut_path.exists() {
        fs::remove_file(&shortcut_path).map_err(|e| {
            format!(
                "Failed to remove Start Menu shortcut '{}': {e}",
                shortcut_path.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn remove_start_menu_shortcut() -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn to_wide_null(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn set_reg_sz(
    key: windows_sys::Win32::System::Registry::HKEY,
    name: &str,
    value: &str,
) -> Result<(), String> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RegSetValueExW, REG_SZ};

    let wide_name = to_wide_null(name);
    let wide_val = to_wide_null(value);
    let byte_len = u32::try_from(wide_val.len() * std::mem::size_of::<u16>())
        .map_err(|_| format!("Registry value '{name}' is too long."))?;

    let status = unsafe {
        RegSetValueExW(
            key,
            wide_name.as_ptr(),
            0,
            REG_SZ,
            wide_val.as_ptr().cast::<u8>(),
            byte_len,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "Failed to write registry value '{name}' (code {status})."
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn set_reg_dword(
    key: windows_sys::Win32::System::Registry::HKEY,
    name: &str,
    value: u32,
) -> Result<(), String> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RegSetValueExW, REG_DWORD};

    let wide_name = to_wide_null(name);
    let bytes = value.to_ne_bytes();

    let status = unsafe {
        RegSetValueExW(
            key,
            wide_name.as_ptr(),
            0,
            REG_DWORD,
            bytes.as_ptr(),
            u32::try_from(bytes.len()).expect("DWORD length fits in u32"),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "Failed to write registry value '{name}' (code {status})."
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn register_uninstall_entry(install_dir: &Path) -> Result<(), String> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyW, HKEY, HKEY_CURRENT_USER,
    };

    let subkey = to_wide_null(UNINSTALL_REG_SUBKEY);
    let mut key: HKEY = std::ptr::null_mut();
    let status = unsafe { RegCreateKeyW(HKEY_CURRENT_USER, subkey.as_ptr(), &mut key) };
    if status != ERROR_SUCCESS {
        return Err(format!(
            "Failed to open Uninstall registry key (code {status})."
        ));
    }

    let install_location = install_dir.display().to_string();
    let uninstall_string = format_uninstall_command(install_dir);
    let display_icon = format!("{},0", install_dir.join("geminilink.exe").display());

    let write_res = (|| {
        set_reg_sz(key, "DisplayName", APP_NAME)?;
        set_reg_sz(key, "DisplayVersion", APP_VERSION)?;
        set_reg_sz(key, "Publisher", APP_PUBLISHER)?;
        set_reg_sz(key, "InstallLocation", &install_location)?;
        set_reg_sz(key, "DisplayIcon", &display_icon)?;
        set_reg_sz(key, "UninstallString", &uninstall_string)?;
        set_reg_dword(key, "NoModify", 1)?;
        set_reg_dword(key, "NoRepair", 1)?;
        Ok(())
    })();

    unsafe {
        RegCloseKey(key);
    }

    write_res
}

#[cfg(not(windows))]
fn register_uninstall_entry(_install_dir: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn remove_uninstall_entry() -> Result<(), String> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{RegDeleteKeyW, HKEY_CURRENT_USER};

    let subkey = to_wide_null(UNINSTALL_REG_SUBKEY);
    let status = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, subkey.as_ptr()) };
    if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
        return Err(format!(
            "Failed to remove Uninstall registry key (code {status})."
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
fn remove_uninstall_entry() -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn show_message_box(title: &str, body: &str, flags: u32) -> i32 {
    use windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW;

    let w_title = to_wide_null(title);
    let w_body = to_wide_null(body);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            w_body.as_ptr(),
            w_title.as_ptr(),
            flags,
        )
    }
}

#[cfg(windows)]
fn confirm_dialog(title: &str, body: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{IDOK, MB_ICONQUESTION, MB_OKCANCEL};
    show_message_box(title, body, MB_OKCANCEL | MB_ICONQUESTION) == IDOK
}

#[cfg(not(windows))]
fn confirm_dialog(_title: &str, _body: &str) -> bool {
    true
}

#[cfg(windows)]
fn info_dialog(title: &str, body: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONINFORMATION, MB_OK};
    let _ = show_message_box(title, body, MB_OK | MB_ICONINFORMATION);
}

#[cfg(not(windows))]
fn info_dialog(_title: &str, _body: &str) {}

#[cfg(windows)]
fn error_dialog(title: &str, body: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK};
    let _ = show_message_box(title, body, MB_OK | MB_ICONERROR);
}

#[cfg(not(windows))]
fn error_dialog(_title: &str, _body: &str) {}

fn run_install(opts: &CliOptions) -> Result<Option<InstallSummary>, String> {
    let install_dir = match &opts.dir {
        Some(dir) => dir.clone(),
        None => default_install_dir()?,
    };
    let default_source;
    let payload = if let Some(dir) = &opts.source_dir {
        PayloadSource::Directory(dir)
    } else if let Some(app_exe) = EMBEDDED_APP_EXE {
        PayloadSource::Embedded {
            app_exe,
            license: EMBEDDED_LICENSE,
            notice: EMBEDDED_NOTICE,
        }
    } else {
        default_source = default_source_dir().map_err(|e| {
            format!("{e} (This build does not embed geminilink.exe; pass --source-dir <path>.)")
        })?;
        PayloadSource::Directory(&default_source)
    };

    if !opts.quiet {
        let prompt = format!(
            "Install {APP_NAME} {APP_VERSION} for the current user?\n\n\
             Location: {}\n\n\
             No administrator permissions are required.",
            install_dir.display()
        );
        if !confirm_dialog(&format!("{APP_NAME} Setup"), &prompt) {
            return Ok(None);
        }
    }

    let current_exe = env::current_exe().ok();
    let copied_files = install_into(payload, &install_dir, current_exe.as_deref()).map_err(
        |e| {
            if opts.source_dir.is_none() && EMBEDDED_APP_EXE.is_none() {
                format!(
                    "{e}\nThis build does not embed geminilink.exe; place the files next to {SETUP_EXE_NAME} or pass --source-dir <path>."
                )
            } else {
                e
            }
        },
    )?;

    if !opts.no_shell {
        create_start_menu_shortcut(&install_dir)?;
        register_uninstall_entry(&install_dir)?;
    }

    Ok(Some(InstallSummary {
        install_dir,
        copied_files,
        shell_registered: !opts.no_shell,
    }))
}

fn run_uninstall(opts: &CliOptions) -> Result<Option<UninstallSummary>, String> {
    let install_dir = match &opts.dir {
        Some(dir) => dir.clone(),
        None => default_install_dir()?,
    };

    if !opts.quiet {
        let data_note = if opts.purge_data {
            "Saved settings and recovery copies will also be removed."
        } else {
            "Saved settings and recovery copies will be kept."
        };
        let prompt = format!(
            "Remove {APP_NAME} from your account?\n\n\
             Location: {}\n\n\
             {data_note}",
            install_dir.display()
        );
        if !confirm_dialog(&format!("{APP_NAME} Uninstall"), &prompt) {
            return Ok(None);
        }
    }

    let current_exe = env::current_exe().ok();
    let data_dirs = default_user_data_dirs();
    let mut summary = uninstall_from(
        &install_dir,
        current_exe.as_deref(),
        opts.purge_data,
        &data_dirs,
    )?;

    if !opts.no_shell {
        remove_start_menu_shortcut()?;
        remove_uninstall_entry()?;
        summary.shell_removed = true;
    }

    Ok(Some(summary))
}

fn run() -> Result<(), String> {
    let opts = parse_args(env::args_os().skip(1))?;

    match opts.action {
        Action::Help => {
            let text = usage_text();
            println!("{text}");
            if !opts.quiet {
                info_dialog(&format!("{APP_NAME} Setup"), &text);
            }
            Ok(())
        }
        Action::Install => {
            if let Some(summary) = run_install(&opts)? {
                if !opts.quiet {
                    let shell_note = if summary.shell_registered {
                        "\n\nA Start Menu shortcut and Windows Apps entry were added."
                    } else {
                        ""
                    };
                    let msg = format!(
                        "{APP_NAME} {APP_VERSION} is installed at:\n{}{shell_note}",
                        summary.install_dir.display()
                    );
                    info_dialog(&format!("{APP_NAME} Setup"), &msg);
                }
            }
            Ok(())
        }
        Action::Uninstall => {
            if let Some(summary) = run_uninstall(&opts)? {
                if !opts.quiet {
                    let cleanup_note = if summary.self_delete_scheduled {
                        "\nThe installer file will finish removing itself after this window closes."
                    } else {
                        ""
                    };
                    let data_note = if opts.purge_data {
                        "\nSaved settings and recovery copies were removed."
                    } else {
                        "\nSaved settings and recovery copies were kept."
                    };
                    let msg = format!(
                        "{APP_NAME} was removed from:\n{}{cleanup_note}{data_note}",
                        summary.install_dir.display()
                    );
                    info_dialog(&format!("{APP_NAME} Uninstall"), &msg);
                }
            }
            Ok(())
        }
    }
}

fn main() {
    let quiet = env::args_os().skip(1).any(|a| a == "--quiet");
    if let Err(err) = run() {
        eprintln!("Error: {err}");
        if !quiet {
            error_dialog(&format!("{APP_NAME} Setup"), &err);
        }
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_nanos();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!(
            "geminilink-installer-test-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn seed_source_dir(dir: &Path) -> PathBuf {
        fs::write(dir.join("geminilink.exe"), b"fake-app-binary").expect("write app exe");
        fs::write(dir.join("LICENSE"), b"AGPL-3.0").expect("write license");
        fs::write(dir.join("NOTICE.txt"), b"notice").expect("write notice");
        let setup = dir.join(SETUP_EXE_NAME);
        fs::write(&setup, b"fake-setup-binary").expect("write setup exe");
        setup
    }

    #[test]
    fn parse_args_defaults_and_flags() {
        let empty = parse_args(os_args(&[])).expect("default args");
        assert_eq!(empty.action, Action::Install);
        assert!(!empty.explicit_install);
        assert!(!empty.no_shell);
        assert!(!empty.purge_data);
        assert!(!empty.quiet);

        let install = parse_args(os_args(&[
            "--install",
            "--dir",
            r"C:\Apps\geminilink",
            "--source-dir",
            r"C:\Stage",
            "--no-shell",
            "--quiet",
        ]))
        .expect("install args");
        assert_eq!(install.action, Action::Install);
        assert!(install.explicit_install);
        assert_eq!(install.dir, Some(PathBuf::from(r"C:\Apps\geminilink")));
        assert_eq!(install.source_dir, Some(PathBuf::from(r"C:\Stage")));
        assert!(install.no_shell);
        assert!(install.quiet);

        let uninstall = parse_args(os_args(&["--uninstall", "--purge-data", "--quiet"]))
            .expect("uninstall args");
        assert_eq!(uninstall.action, Action::Uninstall);
        assert!(uninstall.purge_data);
        assert!(uninstall.quiet);

        let help = parse_args(os_args(&["--help"])).expect("help arg");
        assert_eq!(help.action, Action::Help);
    }

    #[test]
    fn parse_args_rejects_invalid_combinations() {
        assert!(parse_args(os_args(&["--install", "--uninstall"])).is_err());
        assert!(parse_args(os_args(&["--purge-data"])).is_err());
        assert!(parse_args(os_args(&["--dir"])).is_err());
        assert!(parse_args(os_args(&["--source-dir"])).is_err());
        assert!(parse_args(os_args(&["--bogus"])).is_err());
    }

    #[test]
    fn install_and_uninstall_preserve_external_data_without_purge() {
        let root = temp_dir("flow");
        let src = root.join("src");
        let dst = root.join("app");
        let config_dir = root.join("appdata-geminilink");
        let recovery_dir = root.join("localappdata-geminilink").join("recovery");
        fs::create_dir_all(&src).expect("create src");
        fs::create_dir_all(&config_dir).expect("create config dir");
        fs::create_dir_all(&recovery_dir).expect("create recovery dir");
        fs::write(config_dir.join("config.json"), b"{}").expect("write config");
        fs::write(recovery_dir.join("snap.bin"), b"backup").expect("write backup");

        let setup_exe = seed_source_dir(&src);
        let copied = install_into(PayloadSource::Directory(&src), &dst, Some(&setup_exe))
            .expect("install files");
        assert_eq!(
            copied,
            vec![
                "geminilink.exe",
                "LICENSE",
                "NOTICE.txt",
                "geminilink-setup.exe"
            ]
        );
        for name in &copied {
            assert!(dst.join(name).is_file(), "missing installed file {name}");
        }
        assert_eq!(
            fs::read(dst.join("geminilink.exe")).expect("read app"),
            b"fake-app-binary"
        );
        assert_eq!(
            fs::read(dst.join(SETUP_EXE_NAME)).expect("read setup"),
            b"fake-setup-binary"
        );

        let data_dirs = vec![config_dir.clone(), recovery_dir.clone()];
        let summary = uninstall_from(&dst, Some(&setup_exe), false, &data_dirs)
            .expect("uninstall without purge");
        assert!(summary.removed_dir);
        assert!(!summary.self_delete_scheduled);
        assert!(summary.purged_data_dirs.is_empty());
        assert!(!dst.exists());
        assert!(config_dir.join("config.json").is_file());
        assert!(recovery_dir.join("snap.bin").is_file());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn install_embedded_payload_works_without_sibling_files() {
        let root = temp_dir("embedded");
        let solo_dir = root.join("solo");
        let dst = root.join("app");
        fs::create_dir_all(&solo_dir).expect("create solo dir");
        let setup_exe = solo_dir.join(SETUP_EXE_NAME);
        fs::write(&setup_exe, b"standalone-setup-binary").expect("write setup exe");

        let app_bytes = b"embedded-app-binary";
        let license_bytes = b"embedded-license-text";
        let notice_bytes = b"embedded-notice-text";
        let copied = install_into(
            PayloadSource::Embedded {
                app_exe: app_bytes,
                license: license_bytes,
                notice: notice_bytes,
            },
            &dst,
            Some(&setup_exe),
        )
        .expect("install embedded payload");
        assert_eq!(
            copied,
            vec![
                "geminilink.exe",
                "LICENSE",
                "NOTICE.txt",
                "geminilink-setup.exe"
            ]
        );
        assert_eq!(
            fs::read(dst.join("geminilink.exe")).expect("read app"),
            app_bytes
        );
        assert_eq!(
            fs::read(dst.join("LICENSE")).expect("read license"),
            license_bytes
        );
        assert_eq!(
            fs::read(dst.join("NOTICE.txt")).expect("read notice"),
            notice_bytes
        );
        assert_eq!(
            fs::read(dst.join(SETUP_EXE_NAME)).expect("read setup"),
            b"standalone-setup-binary"
        );

        let summary =
            uninstall_from(&dst, Some(&setup_exe), false, &[]).expect("uninstall embedded install");
        assert!(summary.removed_dir);
        assert!(!summary.self_delete_scheduled);
        assert!(!dst.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn install_same_directory_is_idempotent_and_missing_file_fails() {
        let root = temp_dir("idempotent");
        let setup_exe = seed_source_dir(&root);

        let copied = install_into(PayloadSource::Directory(&root), &root, Some(&setup_exe))
            .expect("in-place install");
        assert_eq!(copied.len(), 4);
        assert!(root.join("geminilink.exe").is_file());
        assert!(root.join(SETUP_EXE_NAME).is_file());

        let empty_src = root.join("empty");
        fs::create_dir_all(&empty_src).expect("create empty src");
        let target = root.join("target");
        let err = install_into(PayloadSource::Directory(&empty_src), &target, None)
            .expect_err("missing payload fails");
        assert!(err.contains("geminilink.exe"));
        assert!(!target.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_with_purge_removes_data_dirs_and_keeps_non_empty_install_dir() {
        let root = temp_dir("purge");
        let src = root.join("src");
        let dst = root.join("app");
        let config_dir = root.join("appdata-geminilink");
        let recovery_parent = root.join("geminilink");
        let recovery_dir = recovery_parent.join("recovery");
        fs::create_dir_all(&src).expect("create src");
        fs::create_dir_all(&config_dir).expect("create config dir");
        fs::create_dir_all(&recovery_dir).expect("create recovery dir");
        fs::write(config_dir.join("config.json"), b"{}").expect("write config");
        fs::write(recovery_dir.join("snap.bin"), b"backup").expect("write backup");

        let setup_exe = seed_source_dir(&src);
        install_into(PayloadSource::Directory(&src), &dst, Some(&setup_exe)).expect("install");
        fs::write(dst.join("user-note.txt"), b"keep").expect("write extra file");

        let data_dirs = vec![config_dir.clone(), recovery_dir.clone()];
        let summary =
            uninstall_from(&dst, Some(&setup_exe), true, &data_dirs).expect("uninstall with purge");
        assert!(!summary.removed_dir);
        assert!(dst.join("user-note.txt").is_file());
        assert!(!dst.join("geminilink.exe").exists());
        assert!(!config_dir.exists());
        assert!(!recovery_dir.exists());
        assert!(!recovery_parent.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn uninstall_command_quotes_paths_with_spaces() {
        let dir = Path::new(r"C:\Users\Example User\AppData\Local\Programs\geminilink");
        let cmd = format_uninstall_command(dir);
        assert_eq!(
            cmd,
            r#""C:\Users\Example User\AppData\Local\Programs\geminilink\geminilink-setup.exe" --uninstall --dir "C:\Users\Example User\AppData\Local\Programs\geminilink""#
        );
    }
}
