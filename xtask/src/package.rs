//! `cargo xtask package`: release packages for users, written to `dist/`.
//!
//! | Host | Package |
//! |---|---|
//! | macOS | `…-macos-universal.zip`: arm64 + x86_64 `.plugin` bundle (ad-hoc signed), `install.command`, `uninstall.command` |
//! | Linux | `…-linux-<arch>.tar.gz`: plugin folder and `install.sh` |
//! | Windows | `…-windows-<arch>.zip` with the plugin folder, and `…-windows-<arch>-installer.exe` when NSIS's `makensis` is installed |
//!
//! `--target` picks the Linux or Windows architecture; macOS always builds
//! both and joins them with `lipo`. Packages are built on their own OS: the
//! bundle layout, signing and archive tools are the host's.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{PLUGIN, REPOSITORY, build, copy, lay_out, library_file, workspace_root};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Builds the package for this host and returns its path.
pub fn package(target: Option<&str>) -> Result<PathBuf, String> {
    let dist = workspace_root().join("dist");
    fs::create_dir_all(&dist).map_err(|e| e.to_string())?;
    if cfg!(target_os = "macos") {
        if target.is_some() {
            return Err("macOS packages are always universal; drop --target".into());
        }
        macos(&dist)
    } else if cfg!(target_os = "windows") {
        windows(&dist, target)
    } else {
        linux(&dist, target)
    }
}

/// A fresh, empty staging folder `dist/<name>`.
fn stage(dist: &Path, name: &str) -> Result<PathBuf, String> {
    let dir = dist.join(name);
    if dir.exists() {
        fs::remove_dir_all(&dir).map_err(|e| format!("clearing {}: {e}", dir.display()))?;
    }
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn write(path: &Path, contents: &str, executable: bool) -> Result<(), String> {
    fs::write(path, contents).map_err(|e| format!("writing {}: {e}", path.display()))?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

fn run(command: &mut Command) -> Result<(), String> {
    let status = command
        .status()
        .map_err(|e| format!("running {command:?}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{command:?} failed: {status}"))
    }
}

/// The licence and a short README in every package.
fn common_files(dir: &Path, install: &str) -> Result<(), String> {
    copy(&workspace_root().join("LICENSE"), &dir.join("LICENSE"))?;
    let readme = format!(
        "Teleport RS {VERSION}\n\
         ====================\n\n\
         Sends video and audio between OBS Studio instances on a local network.\n\
         Requires OBS Studio 32.0 or newer.\n\n\
         Install\n-------\n\n{install}\n\n\
         Documentation and source code: {REPOSITORY}\n\
         Licence: GPL-2.0-or-later (see LICENSE).\n"
    );
    write(&dir.join("README.txt"), &readme, false)
}

fn macos(dist: &Path) -> Result<PathBuf, String> {
    const TARGETS: [&str; 2] = ["aarch64-apple-darwin", "x86_64-apple-darwin"];
    let mut libraries = Vec::new();
    for target in TARGETS {
        libraries.push(build(true, Some(target))?.join(library_file(Some(target))));
    }
    let os_arch = "macos-universal";
    let name = format!("{PLUGIN}-{VERSION}-{os_arch}");
    let dir = stage(dist, &name)?;
    let universal = dist.join(format!("{name}.dylib"));
    run(Command::new("lipo")
        .arg("-create")
        .args(&libraries)
        .arg("-output")
        .arg(&universal))?;
    lay_out(&dir, &universal, os_arch)?;
    fs::remove_file(&universal).map_err(|e| e.to_string())?;

    write(&dir.join("install.command"), MACOS_INSTALL, true)?;
    write(&dir.join("uninstall.command"), MACOS_UNINSTALL, true)?;
    common_files(
        &dir,
        "Quit OBS, then open install.command (right-click > Open the first\n\
         time, because it is downloaded). It copies obs-teleport-rs.plugin to\n\
         ~/Library/Application Support/obs-studio/plugins and clears the\n\
         download quarantine. Or copy the bundle there yourself and run\n\
         xattr -dr com.apple.quarantine on it.",
    )?;

    let zip = dist.join(format!("{name}.zip"));
    let _ = fs::remove_file(&zip);
    // ditto keeps the bundle's signature and the scripts' modes.
    run(Command::new("ditto")
        .args(["-c", "-k", "--sequesterRsrc", "--keepParent"])
        .arg(&dir)
        .arg(&zip))?;
    Ok(zip)
}

const MACOS_INSTALL: &str = r#"#!/bin/sh
# Installs Teleport RS for this user. Quit OBS first.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
dest="$HOME/Library/Application Support/obs-studio/plugins"
mkdir -p "$dest"
rm -rf "$dest/obs-teleport-rs.plugin"
cp -R "$here/obs-teleport-rs.plugin" "$dest/"
xattr -dr com.apple.quarantine "$dest/obs-teleport-rs.plugin" 2>/dev/null || true
echo "Installed $dest/obs-teleport-rs.plugin. Start OBS to use it."
"#;

const MACOS_UNINSTALL: &str = r#"#!/bin/sh
# Removes Teleport RS for this user. Quit OBS first.
set -eu
rm -rf "$HOME/Library/Application Support/obs-studio/plugins/obs-teleport-rs.plugin"
echo "Removed Teleport RS."
"#;

/// `x86_64` or `aarch64`, from the target triple or the host.
fn arch(target: Option<&str>) -> &str {
    target
        .and_then(|t| t.split('-').next())
        .unwrap_or(env::consts::ARCH)
}

fn linux(dist: &Path, target: Option<&str>) -> Result<PathBuf, String> {
    let library = build(true, target)?.join(library_file(target));
    let os_arch = format!("linux-{}", arch(target));
    let name = format!("{PLUGIN}-{VERSION}-{os_arch}");
    let dir = stage(dist, &name)?;
    lay_out(&dir, &library, &os_arch)?;
    write(&dir.join("install.sh"), LINUX_INSTALL, true)?;
    common_files(
        &dir,
        "Quit OBS, then run ./install.sh. It copies the obs-teleport-rs folder\n\
         to ~/.local/share/obs-studio/plugins, where OBS 33 and newer look, and\n\
         to ~/.config/obs-studio/plugins for OBS 32. Pass --uninstall to remove\n\
         both.\n\
         Built on Ubuntu 24.04 (glibc 2.39); the Flatpak OBS is not supported.",
    )?;
    let archive = dist.join(format!("{name}.tar.gz"));
    run(Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(dist)
        .arg(&name))?;
    Ok(archive)
}

const LINUX_INSTALL: &str = r#"#!/bin/sh
# Installs Teleport RS for this user; --uninstall removes it. Quit OBS first.
# OBS 33 loads plugins from $XDG_DATA_HOME; OBS 32 only from $XDG_CONFIG_HOME,
# which OBS 33 flags as legacy and skips when the plugin already loaded.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
plugin=obs-teleport-rs
new="${XDG_DATA_HOME:-$HOME/.local/share}/obs-studio/plugins"
legacy="${XDG_CONFIG_HOME:-$HOME/.config}/obs-studio/plugins"
rm -rf "$new/$plugin" "$legacy/$plugin"
if [ "${1:-}" = "--uninstall" ]; then
    echo "Removed Teleport RS."
    exit 0
fi
mkdir -p "$new" "$legacy"
# Each location gets only its own layout: <plugin>/<plugin>.so for OBS 33,
# <plugin>/bin/64bit/<plugin>.so for OBS 32.
cp -R "$here/$plugin" "$new/"
rm -rf "$new/$plugin/bin"
cp -R "$here/$plugin" "$legacy/"
rm -f "$legacy/$plugin/$plugin.so"
echo "Installed $new/$plugin (OBS 33 and newer)"
echo "and $legacy/$plugin (OBS 32). Start OBS to use it."
"#;

fn windows(dist: &Path, target: Option<&str>) -> Result<PathBuf, String> {
    let library = build(true, target)?.join(library_file(target));
    let arch = match arch(target) {
        "aarch64" => "arm64",
        _ => "x64",
    };
    let os_arch = format!("windows-{arch}");
    let name = format!("{PLUGIN}-{VERSION}-{os_arch}");
    let dir = stage(dist, &name)?;
    lay_out(&dir, &library, &os_arch)?;
    common_files(
        &dir,
        "Run the installer, or copy the obs-teleport-rs folder to\n\
         C:\\ProgramData\\obs-studio\\plugins. Quit OBS first.",
    )?;
    let zip = dist.join(format!("{name}.zip"));
    let _ = fs::remove_file(&zip);
    // Windows' bsdtar writes a zip when the name ends in .zip.
    run(Command::new("tar")
        .arg("-a")
        .arg("-cf")
        .arg(&zip)
        .arg("-C")
        .arg(dist)
        .arg(&name))?;

    let Some(makensis) = makensis() else {
        eprintln!("xtask: makensis not found; skipping the installer");
        return Ok(zip);
    };
    let installer = dist.join(format!("{name}-installer.exe"));
    let script = dist.join(format!("{name}.nsi"));
    write(&script, &nsis_script(&dir, &installer), false)?;
    run(Command::new(makensis).arg("/V2").arg(&script))?;
    Ok(installer)
}

fn makensis() -> Option<PathBuf> {
    let installed = PathBuf::from(r"C:\Program Files (x86)\NSIS\makensis.exe");
    if installed.exists() {
        return Some(installed);
    }
    Command::new("makensis")
        .arg("/VERSION")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|_| PathBuf::from("makensis"))
}

/// An installer for all users into `%ProgramData%\obs-studio\plugins`, with
/// an uninstaller registered in Apps & features.
fn nsis_script(stage: &Path, installer: &Path) -> String {
    let source = stage.join(PLUGIN).display().to_string();
    let installer = installer.display().to_string();
    format!(
        r#"Unicode true
!include LogicLib.nsh
Name "Teleport RS {VERSION}"
OutFile "{installer}"
RequestExecutionLevel admin
SetCompressor /SOLID lzma
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\{PLUGIN}"

Page directory
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

Function .onInit
    SetShellVarContext all
    ${{If}} $INSTDIR == ""
        StrCpy $INSTDIR "$APPDATA\obs-studio\plugins\{PLUGIN}"
    ${{EndIf}}
FunctionEnd

Section
    RMDir /r "$INSTDIR\bin"
    RMDir /r "$INSTDIR\data"
    Delete "$INSTDIR\{PLUGIN}.dll"
    SetOutPath "$INSTDIR"
    File /r "{source}\*"
    WriteUninstaller "$INSTDIR\uninstall.exe"
    WriteRegStr HKLM "${{UNINSTALL_KEY}}" "DisplayName" "Teleport RS for OBS Studio"
    WriteRegStr HKLM "${{UNINSTALL_KEY}}" "DisplayVersion" "{VERSION}"
    WriteRegStr HKLM "${{UNINSTALL_KEY}}" "Publisher" "obs-teleport-rs"
    WriteRegStr HKLM "${{UNINSTALL_KEY}}" "URLInfoAbout" "{REPOSITORY}"
    WriteRegStr HKLM "${{UNINSTALL_KEY}}" "UninstallString" '"$INSTDIR\uninstall.exe"'
    WriteRegStr HKLM "${{UNINSTALL_KEY}}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
    WriteRegDWORD HKLM "${{UNINSTALL_KEY}}" "NoModify" 1
    WriteRegDWORD HKLM "${{UNINSTALL_KEY}}" "NoRepair" 1
SectionEnd

Function un.onInit
    SetShellVarContext all
FunctionEnd

Section "Uninstall"
    RMDir /r "$INSTDIR\bin"
    RMDir /r "$INSTDIR\data"
    Delete "$INSTDIR\{PLUGIN}.dll"
    Delete "$INSTDIR\uninstall.exe"
    RMDir "$INSTDIR"
    DeleteRegKey HKLM "${{UNINSTALL_KEY}}"
SectionEnd
"#
    )
}
