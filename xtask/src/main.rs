use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const LIMINE_EFI_URL: &str =
    "https://raw.githubusercontent.com/limine-bootloader/limine/v9.x-binary/BOOTX64.EFI";
const QEMU_DEFAULT_PATH: &str = r"C:\Program Files\qemu\qemu-system-x86_64.exe";
const OVMF_DEFAULT_PATH: &str = r"C:\Program Files\qemu\share\edk2-x86_64-code.fd";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let module_path = parse_module_arg(&args);
    let result = match args.first().map(String::as_str) {
        Some("build") => build_esp(module_path.as_deref()),
        Some("run") => run_qemu(module_path.as_deref()),
        _ => {
            eprintln!("usage: cargo xtask <build|run> [--module <path>]");
            Ok(())
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("xtask error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn parse_module_arg(args: &[String]) -> Option<PathBuf> {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--module" {
            return iter.next().map(PathBuf::from);
        }
    }
    None
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask must sit in workspace root")
        .to_path_buf()
}

fn ensure_limine_efi(root: &Path) -> Result<PathBuf, String> {
    let efi_path = root.join("target").join("limine").join("BOOTX64.EFI");
    if efi_path.exists() {
        return Ok(efi_path);
    }

    if let Some(parent) = efi_path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let status = Command::new("curl.exe")
        .args(["-fsSL", "-o"])
        .arg(&efi_path)
        .arg(LIMINE_EFI_URL)
        .status()
        .map_err(|e| format!("failed to start curl.exe: {e}"))?;

    if !status.success() {
        return Err("failed to download Limine BOOTX64.EFI".to_string());
    }

    Ok(efi_path)
}

fn build_kernel(root: &Path) -> Result<PathBuf, String> {
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let status = Command::new(cargo)
        .current_dir(root)
        .args(["build", "-p", "kernel", "--target", "x86_64-unknown-none"])
        .status()
        .map_err(|e| format!("failed to start cargo: {e}"))?;

    if !status.success() {
        return Err("kernel build failed".to_string());
    }

    Ok(root
        .join("target")
        .join("x86_64-unknown-none")
        .join("debug")
        .join("kernel"))
}

fn build_esp(module_path: Option<&Path>) -> Result<(), String> {
    let root = workspace_root();
    let kernel_path = build_kernel(&root)?;
    let limine_efi = ensure_limine_efi(&root)?;
    let esp_dir = root.join("target").join("esp");
    let efi_boot_dir = esp_dir.join("EFI").join("BOOT");
    let boot_dir = esp_dir.join("boot");

    fs::create_dir_all(&efi_boot_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(&boot_dir).map_err(|e| e.to_string())?;

    fs::copy(&limine_efi, efi_boot_dir.join("BOOTX64.EFI")).map_err(|e| e.to_string())?;
    fs::copy(&kernel_path, boot_dir.join("kernel")).map_err(|e| e.to_string())?;

    let desktop_dst = boot_dir.join("desktop");
    if let Some(module) = module_path {
        fs::copy(module, &desktop_dst).map_err(|e| e.to_string())?;
        let conf = "timeout: 0\n\n/Ferrum\n    protocol: limine\n    path: boot():/boot/kernel\n    module_path: boot():/boot/desktop\n";
        fs::write(esp_dir.join("limine.conf"), conf).map_err(|e| e.to_string())?;
    } else {
        let _ = fs::remove_file(&desktop_dst);
        fs::copy(root.join("limine.conf"), esp_dir.join("limine.conf")).map_err(|e| e.to_string())?;
    }

    Ok(())
}

fn find_qemu() -> PathBuf {
    let default = PathBuf::from(QEMU_DEFAULT_PATH);
    if default.exists() {
        default
    } else {
        PathBuf::from("qemu-system-x86_64")
    }
}

fn run_qemu(module_path: Option<&Path>) -> Result<(), String> {
    build_esp(module_path)?;
    let root = workspace_root();
    let ovmf = PathBuf::from(OVMF_DEFAULT_PATH);
    if !ovmf.exists() {
        return Err(format!("OVMF firmware not found at {}", ovmf.display()));
    }

    let pflash_arg = format!("if=pflash,format=raw,readonly=on,file={}", ovmf.display());
    let drive_arg = "format=raw,file=fat:rw:target/esp";

    let status = Command::new(find_qemu())
        .current_dir(&root)
        .args([
            "-M",
            "q35",
            "-m",
            "256M",
            "-cpu",
            "max",
            "-serial",
            "stdio",
            "-no-reboot",
            "-drive",
        ])
        .arg(pflash_arg)
        .arg("-drive")
        .arg(drive_arg)
        .status()
        .map_err(|e| format!("failed to start qemu: {e}"))?;

    if !status.success() {
        return Err(format!("qemu exited with status {status}"));
    }

    Ok(())
}
