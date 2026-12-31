//! Builds the Linux version of the shared web interface. The files in
//! Nearo/Web are used as they are, with the wording and additions in linux/ui.

use std::path::Path;

fn main() {
    let web = Path::new("../Nearo/Web");
    let out = std::env::var("OUT_DIR").expect("cargo sets OUT_DIR");
    let out = Path::new(&out);
    let read = |path: &Path| {
        println!("cargo:rerun-if-changed={}", path.display());
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    };

    let mut script = read(&web.join("NearoWeb.js"));
    let changes = read(Path::new("ui/changes.txt"));
    for block in changes.split("<<<<\n").skip(1) {
        let block = block.split("\n>>>>").next().unwrap();
        let (from, to) = block.split_once("\n====\n").expect("each change needs a ==== line");
        assert_eq!(script.matches(from).count(), 1, "ui/changes.txt: this text must appear once in NearoWeb.js:\n{from}");
        script = script.replacen(from, to, 1);
    }
    // The additions go before the last line, which starts the interface.
    let start = script.rfind("\npoll();").expect("NearoWeb.js ends by calling poll()");
    script.insert_str(start, &read(Path::new("ui/linux.js")));
    for word in ["Mac", "Finder"] {
        let left = script.lines().find(|l| l.contains(&format!(" {word}")) || l.contains(&format!("\"{word}")));
        assert!(left.is_none(), "“{word}” is still in the interface; add it to ui/changes.txt:\n{}", left.unwrap_or_default());
    }

    std::fs::write(out.join("workspace.js"), script).unwrap();
    std::fs::write(out.join("workspace.css"), read(&web.join("NearoWeb.css")) + &read(Path::new("ui/linux.css"))).unwrap();
    std::fs::write(out.join("index.html"), read(&web.join("NearoWeb.html"))).unwrap();
    tauri_build::build();
}
