use std::{env, fs, path::Path};

fn main() {
    let package = Path::new("../../skills/agentlaw");
    let skill = package.join("SKILL.md");
    println!("cargo:rerun-if-changed={}", skill.display());
    let source = fs::read_to_string(&skill).expect("packaged Agentlaw skill");
    let mut lines = source.lines();
    assert_eq!(lines.next(), Some("---"), "missing skill front matter");
    let mut names = Vec::new();
    loop {
        let line = lines.next().expect("unterminated skill front matter");
        if line == "---" {
            break;
        }
        if let Some(name) = line.strip_prefix("name:") {
            names.push(name.trim());
        }
    }
    let [name] = names.as_slice() else {
        panic!("expected exactly one skill name");
    };
    assert!(!name.is_empty(), "empty skill name");
    let marker = "<!-- agentlaw:rule-cleanup -->";
    let mut matches = source
        .lines()
        .enumerate()
        .filter(|(_, line)| *line == marker);
    let (index, _) = matches.next().expect("missing cleanup marker");
    assert!(matches.next().is_none(), "duplicate cleanup marker");
    let heading = source
        .lines()
        .nth(index + 1)
        .and_then(|line| line.strip_prefix("## "))
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .expect("missing or empty cleanup heading");
    assert_eq!(
        source
            .lines()
            .filter_map(|line| line.strip_prefix("## "))
            .filter(|title| title.trim() == heading)
            .count(),
        1,
        "ambiguous cleanup heading"
    );
    let file = skill.strip_prefix(package).expect("package-relative guide");
    let out = env::var_os("OUT_DIR").expect("output directory");
    for (key, value) in [
        ("cleanup-skill", *name),
        ("cleanup-file", file.to_str().expect("UTF-8 guide path")),
        ("cleanup-section", heading),
    ] {
        fs::write(Path::new(&out).join(key), value).expect("write cleanup guide reference");
    }
}
