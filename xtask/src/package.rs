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
         Send gameplay and sound over your local network to a second PC.\n\
         Requires OBS Studio 32.0 or newer.\n\n\
         Install\n-------\n\n{install}\n\n\
         First stream\n------------\n\n\
         1. Install on both PCs and open OBS on each. Use wired Ethernet.\n\
         2. On the gaming PC, open Tools > Teleport RS and enable\n\
            \"Send this OBS's output\". Use Open only on a trusted network.\n\
         3. On the streaming PC, open Tools > Teleport RS, pick the stream and\n\
            click \"Add to current scene\". Check the picture and audio meter\n\
            before going live.\n\n\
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
    let folder = lay_out(&dir, &library, &os_arch)?;
    portable_layout(&folder, &dir.join(PORTABLE))?;
    common_files(
        &dir,
        "Quit OBS first. Run the installer, or copy the obs-teleport-rs folder\n\
         to C:\\ProgramData\\obs-studio\\plugins.\n\n\
         Portable OBS Studio (portable_mode.txt or --portable) does not load\n\
         plugins from C:\\ProgramData. Pick \"A portable OBS Studio\" in the\n\
         installer, or copy everything inside the portable-obs folder into the\n\
         OBS Studio folder, the one with bin, data and obs-plugins in it.",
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

/// The folder in the Windows package laid out like a portable OBS Studio's.
const PORTABLE: &str = "portable-obs";

/// The plugin laid out relative to a portable OBS Studio's folder, which
/// skips `%ProgramData%` (OBS 32's `AddExtraModulePaths`, OBS 33's
/// `PluginModuleLoader_Windows.cpp`). OBS 33 loads
/// `plugins/<plugin>/<plugin>.dll` in portable mode and then skips the copy
/// in `obs-plugins/64bit`; OBS 32 knows only `obs-plugins/64bit` with its
/// data in `data/obs-plugins/<plugin>`.
fn portable_layout(folder: &Path, root: &Path) -> Result<(), String> {
    let dll = format!("{PLUGIN}.dll");
    let data = folder.join("data");
    let new = root.join("plugins").join(PLUGIN);
    fs::create_dir_all(&new).map_err(|e| e.to_string())?;
    copy(&folder.join(&dll), &new.join(&dll))?;
    copy_tree(&data, &new.join("data"))?;
    let legacy = root.join("obs-plugins/64bit");
    fs::create_dir_all(&legacy).map_err(|e| e.to_string())?;
    copy(&folder.join(&dll), &legacy.join(&dll))?;
    copy_tree(&data, &root.join("data/obs-plugins").join(PLUGIN))
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir_all(to).map_err(|e| format!("creating {}: {e}", to.display()))?;
    let entries = fs::read_dir(from).map_err(|e| format!("reading {}: {e}", from.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        let target = to.join(entry.file_name());
        if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            copy(&entry.path(), &target)?;
        }
    }
    Ok(())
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
/// an uninstaller registered in Apps & features, or into a portable OBS
/// Studio's folder (the `portable-obs` layout), picked on its first page or
/// with `/PORTABLE=<folder>`. A portable install is not registered: its
/// uninstaller is `plugins\obs-teleport-rs\uninstall.exe` in that folder.
fn nsis_script(stage: &Path, installer: &Path) -> String {
    let source = stage.join(PLUGIN).display().to_string();
    let portable = stage.join(PORTABLE).display().to_string();
    let installer = installer.display().to_string();
    format!(
        r#"Unicode true
!include LogicLib.nsh
!include FileFunc.nsh
!include nsDialogs.nsh
Name "Teleport RS {VERSION}"
OutFile "{installer}"
RequestExecutionLevel admin
SetCompressor /SOLID lzma
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\{PLUGIN}"

; 1 when installing into (or uninstalling from) a portable OBS Studio.
Var Portable
; That OBS Studio's folder, the one with bin, data and obs-plugins in it.
Var OBSRoot
Var RadioInstalled
Var RadioPortable
Var FolderField
Var BrowseButton

Page custom LocationShow LocationLeave
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles

Function .onInit
    SetShellVarContext all
    ${{GetParameters}} $1
    ClearErrors
    ${{GetOptions}} $1 "/PORTABLE=" $OBSRoot
    ${{IfNot}} ${{Errors}}
        StrCpy $Portable 1
        Call NormalizeRoot
        ${{If}} $0 != ""
        ${{AndIf}} ${{Silent}}
            SetErrorLevel 2
            Abort
        ${{EndIf}}
    ${{EndIf}}
    ${{If}} $INSTDIR == ""
        StrCpy $INSTDIR "$APPDATA\obs-studio\plugins\{PLUGIN}"
    ${{EndIf}}
FunctionEnd

; Takes $OBSRoot as typed or picked: drops quotes and a trailing \, and
; climbs out of bin or bin\64bit. Sets $0 to "" if obs64.exe is where OBS
; keeps it, else to the message for the user.
Function NormalizeRoot
    StrCpy $1 $OBSRoot 1
    ${{If}} $1 == '"'
        StrCpy $OBSRoot $OBSRoot "" 1
    ${{EndIf}}
    StrCpy $1 $OBSRoot 1 -1
    ${{If}} $1 == '"'
        StrCpy $OBSRoot $OBSRoot -1
    ${{EndIf}}
    StrCpy $1 $OBSRoot 1 -1
    ${{If}} $1 == "\"
        StrCpy $OBSRoot $OBSRoot -1
    ${{EndIf}}
    ${{GetFileName}} "$OBSRoot" $1
    ${{If}} $1 == "64bit"
        ${{GetParent}} "$OBSRoot" $OBSRoot
        ${{GetFileName}} "$OBSRoot" $1
    ${{EndIf}}
    ${{If}} $1 == "bin"
        ${{GetParent}} "$OBSRoot" $OBSRoot
    ${{EndIf}}
    ${{If}} $OBSRoot == ""
        StrCpy $0 "Pick the portable OBS Studio folder, the one with bin, data and obs-plugins in it."
    ${{ElseIfNot}} ${{FileExists}} "$OBSRoot\bin\64bit\obs64.exe"
        StrCpy $0 "$OBSRoot has no bin\64bit\obs64.exe. Pick the portable OBS Studio folder, the one with bin, data and obs-plugins in it."
    ${{Else}}
        StrCpy $0 ""
    ${{EndIf}}
FunctionEnd

Function LocationShow
    nsDialogs::Create 1018
    Pop $0
    ${{If}} $0 == error
        Abort
    ${{EndIf}}
    ${{NSD_CreateLabel}} 0 0 100% 12u "Add Teleport RS {VERSION} to:"
    Pop $0
    ${{NSD_CreateRadioButton}} 0 18u 100% 12u "OBS Studio installed on this PC (all users)"
    Pop $RadioInstalled
    ${{NSD_CreateRadioButton}} 0 36u 100% 12u "A portable OBS Studio in this folder:"
    Pop $RadioPortable
    ${{NSD_CreateDirRequest}} 12u 52u -72u 12u "$OBSRoot"
    Pop $FolderField
    ${{NSD_CreateBrowseButton}} -56u 51u 56u 14u "Browse..."
    Pop $BrowseButton
    ${{NSD_CreateLabel}} 12u 72u -12u 40u "The folder with bin, data and obs-plugins in it. Portable OBS Studio (portable_mode.txt or --portable) does not load plugins from C:\ProgramData, so it needs its own copy. Quit OBS first."
    Pop $0
    ${{NSD_OnClick}} $RadioInstalled LocationClicked
    ${{NSD_OnClick}} $RadioPortable LocationClicked
    ${{NSD_OnClick}} $BrowseButton LocationBrowse
    ${{If}} $Portable == 1
        ${{NSD_Check}} $RadioPortable
    ${{Else}}
        ${{NSD_Check}} $RadioInstalled
    ${{EndIf}}
    Call LocationUpdate
    nsDialogs::Show
FunctionEnd

Function LocationClicked
    Pop $0
    Call LocationUpdate
FunctionEnd

; The folder field only matters for a portable OBS Studio.
Function LocationUpdate
    ${{NSD_GetState}} $RadioPortable $0
    ${{If}} $0 == ${{BST_CHECKED}}
        EnableWindow $FolderField 1
        EnableWindow $BrowseButton 1
    ${{Else}}
        EnableWindow $FolderField 0
        EnableWindow $BrowseButton 0
    ${{EndIf}}
FunctionEnd

Function LocationBrowse
    Pop $0
    ${{NSD_GetText}} $FolderField $0
    nsDialogs::SelectFolderDialog "Pick the portable OBS Studio folder, the one with bin, data and obs-plugins in it." "$0"
    Pop $0
    ${{If}} $0 != error
        ${{NSD_SetText}} $FolderField "$0"
        ${{NSD_Uncheck}} $RadioInstalled
        ${{NSD_Check}} $RadioPortable
        Call LocationUpdate
    ${{EndIf}}
FunctionEnd

Function LocationLeave
    ${{NSD_GetState}} $RadioPortable $0
    ${{If}} $0 != ${{BST_CHECKED}}
        StrCpy $Portable 0
        Return
    ${{EndIf}}
    ${{NSD_GetText}} $FolderField $OBSRoot
    Call NormalizeRoot
    ${{If}} $0 != ""
        MessageBox MB_OK|MB_ICONEXCLAMATION "$0"
        Abort
    ${{EndIf}}
    ${{NSD_SetText}} $FolderField "$OBSRoot"
    ; OBS reads these from its folder at start (obs-main.cpp); --portable
    ; works without them, and an installed OBS has neither.
    ${{IfNot}} ${{FileExists}} "$OBSRoot\portable_mode.txt"
    ${{AndIfNot}} ${{FileExists}} "$OBSRoot\portable_mode"
    ${{AndIfNot}} ${{FileExists}} "$OBSRoot\obs_portable_mode.txt"
    ${{AndIfNot}} ${{FileExists}} "$OBSRoot\obs_portable_mode"
        MessageBox MB_YESNO|MB_ICONQUESTION "$OBSRoot has no portable_mode.txt. That is fine if you start this OBS with --portable. If it is an ordinary install, choose OBS Studio installed on this PC instead.$\n$\nInstall into $OBSRoot anyway?" IDYES +2
        Abort
    ${{EndIf}}
    StrCpy $Portable 1
FunctionEnd

Section
    ${{If}} $Portable == 1
        StrCpy $INSTDIR "$OBSRoot\plugins\{PLUGIN}"
        RMDir /r "$INSTDIR\data"
        RMDir /r "$OBSRoot\data\obs-plugins\{PLUGIN}"
        SetOutPath "$OBSRoot"
        File /r "{portable}\*"
    ${{Else}}
        RMDir /r "$INSTDIR\bin"
        RMDir /r "$INSTDIR\data"
        Delete "$INSTDIR\{PLUGIN}.dll"
        SetOutPath "$INSTDIR"
        File /r "{source}\*"
    ${{EndIf}}
    WriteUninstaller "$INSTDIR\uninstall.exe"
    ${{If}} $Portable != 1
        WriteRegStr HKLM "${{UNINSTALL_KEY}}" "DisplayName" "Teleport RS for OBS Studio"
        WriteRegStr HKLM "${{UNINSTALL_KEY}}" "DisplayVersion" "{VERSION}"
        WriteRegStr HKLM "${{UNINSTALL_KEY}}" "Publisher" "obs-teleport-rs"
        WriteRegStr HKLM "${{UNINSTALL_KEY}}" "URLInfoAbout" "{REPOSITORY}"
        WriteRegStr HKLM "${{UNINSTALL_KEY}}" "UninstallString" '"$INSTDIR\uninstall.exe"'
        WriteRegStr HKLM "${{UNINSTALL_KEY}}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
        WriteRegDWORD HKLM "${{UNINSTALL_KEY}}" "NoModify" 1
        WriteRegDWORD HKLM "${{UNINSTALL_KEY}}" "NoRepair" 1
    ${{EndIf}}
SectionEnd

; A portable install's uninstaller sits in <OBS>\plugins\{PLUGIN}, two
; levels below the folder with bin\64bit\obs64.exe; %ProgramData%'s has no
; OBS two levels up.
Function un.onInit
    SetShellVarContext all
    ${{If}} ${{FileExists}} "$INSTDIR\..\..\bin\64bit\obs64.exe"
        GetFullPathName $OBSRoot "$INSTDIR\..\.."
        StrCpy $Portable 1
    ${{EndIf}}
FunctionEnd

Section "Uninstall"
    RMDir /r "$INSTDIR\bin"
    RMDir /r "$INSTDIR\data"
    Delete "$INSTDIR\{PLUGIN}.dll"
    Delete "$INSTDIR\uninstall.exe"
    RMDir "$INSTDIR"
    ${{If}} $Portable == 1
        Delete "$OBSRoot\obs-plugins\64bit\{PLUGIN}.dll"
        RMDir /r "$OBSRoot\data\obs-plugins\{PLUGIN}"
        RMDir "$OBSRoot\plugins"
    ${{Else}}
        DeleteRegKey HKLM "${{UNINSTALL_KEY}}"
    ${{EndIf}}
SectionEnd
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_layout_has_obs_32_and_33_paths() {
        let tmp = env::temp_dir().join(format!("{PLUGIN}-portable-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let folder = tmp.join(PLUGIN);
        fs::create_dir_all(folder.join("data")).unwrap();
        fs::write(folder.join(format!("{PLUGIN}.dll")), "dll").unwrap();
        fs::write(folder.join("data/manifest.json"), "{}").unwrap();

        let root = tmp.join(PORTABLE);
        portable_layout(&folder, &root).unwrap();
        for file in [
            "plugins/obs-teleport-rs/obs-teleport-rs.dll",
            "plugins/obs-teleport-rs/data/manifest.json",
            "obs-plugins/64bit/obs-teleport-rs.dll",
            "data/obs-plugins/obs-teleport-rs/manifest.json",
        ] {
            assert!(root.join(file).is_file(), "missing {file}");
        }
        fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn installer_script_installs_both_layouts() {
        let script = nsis_script(Path::new("stage"), Path::new("setup.exe"));
        let portable = Path::new("stage").join(PORTABLE).display().to_string();
        assert!(script.contains(&format!("File /r \"{portable}\\*\"")));
        assert!(script.contains("\"/PORTABLE=\""));
        // The uninstaller tells a portable install from %ProgramData%'s.
        assert!(script.contains(r"$INSTDIR\..\..\bin\64bit\obs64.exe"));
    }
}
