use anyhow::{bail, Context, Result};
use std::{path::Path, process::Command};

pub fn run_tesseract(image_path: &Path, lang: &str) -> Result<String> {
    let output = Command::new("tesseract")
        .arg(image_path)
        .arg("stdout")
        .arg("-l")
        .arg(lang)
        .output()
        .context("failed to start tesseract; ensure it is installed and available in PATH")?;

    if !output.status.success() {
        bail!(
            "tesseract failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}
