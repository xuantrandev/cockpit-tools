fn main() {
    println!("cargo:rerun-if-env-changed=COCKPIT_CLI_VERSION_OVERRIDE");
    if let Ok(version) = std::env::var("COCKPIT_CLI_VERSION_OVERRIDE") {
        println!("cargo:rustc-env=COCKPIT_CLI_VERSION={version}");
        return;
    }

    let package_path = "../../package.json";
    println!("cargo:rerun-if-changed={package_path}");
    let package: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(package_path).expect("read Cockpit package.json"),
    )
    .expect("parse Cockpit package.json");
    let version = package["version"].as_str().expect("Cockpit app version");
    println!("cargo:rustc-env=COCKPIT_CLI_VERSION={version}");
}
