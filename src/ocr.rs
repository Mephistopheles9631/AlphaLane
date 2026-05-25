use anyhow::{bail, Context, Result};
use std::{env, path::{Path, PathBuf}, process::Command};

pub fn tesseract_probe() -> Result<(PathBuf, String)> {
    if let Some(path) = find_bundled_tesseract() {
        if check_tesseract_command(&path) {
            return Ok((path, "bundled".to_string()));
        }
    }

    let path_cmd = PathBuf::from("tesseract");
    if check_tesseract_command(&path_cmd) {
        return Ok((path_cmd, "PATH".to_string()));
    }

    bail!("failed to start tesseract; include a bundled binary or install tesseract in PATH")
}

pub fn run_tesseract(image_path: &Path, lang: &str) -> Result<String> {
    let (tesseract_cmd, _) = tesseract_probe()?;
    let mut command = Command::new(&tesseract_cmd);
    apply_tessdata_prefix_if_available(&mut command, &tesseract_cmd);

    let output = command
        .arg(image_path)
        .arg("stdout")
        .arg("-l")
        .arg(lang)
        .output()
        .with_context(|| format!("failed to start tesseract command {}", tesseract_cmd.display()))?;

    if !output.status.success() {
        bail!(
            "tesseract failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn check_tesseract_command(cmd: &Path) -> bool {
    Command::new(cmd)
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn find_bundled_tesseract() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    let bin_name = if cfg!(windows) { "tesseract.exe" } else { "tesseract" };

    let candidates = [
        exe_dir.join("tesseract").join(bin_name),
        exe_dir.join("tools").join("tesseract").join(bin_name),
        exe_dir.join(bin_name),
    ];

    candidates.into_iter().find(|path| path.is_file())
}

fn apply_tessdata_prefix_if_available(command: &mut Command, tesseract_cmd: &Path) {
    if env::var_os("TESSDATA_PREFIX").is_some() {
        return;
    }

    let Some(bin_dir) = tesseract_cmd.parent() else {
        return;
    };

    let candidates = [bin_dir.join("tessdata"), bin_dir.join("..").join("tessdata")];
    for tessdata in candidates {
        if tessdata.is_dir() {
            command.env("TESSDATA_PREFIX", tessdata);
            return;
        }
    }
}
