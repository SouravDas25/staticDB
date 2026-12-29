use super::*;

fn read(text: &str) -> Result<Config, String> {
    Config::read(text, Path::new("etc"))
}

#[test]
fn every_setting_can_be_given() {
    // PowerShell writes a mark at the beginning, and Windows ends lines in its own way.
    let text = "\u{feff}# Our shop\r\n\
        largest_value = \"10 MB\"\r\n\
        stream_memory = \"1GB\"\r\n\
        stream_buffer = \"512 kb\"\r\n\
        cache_memory = \"0 MB\"\r\n\
        without_missing = true\r\n\
        folders = [\r\n\
          { path = \"one\", limit = \"500 GB\" },\r\n\
          { path = 'two\\three', limit = \"2 TB\" }, # In these quotes, \\ is only a letter.\r\n\
          { path = \"four\" },\r\n\
        ]\r\n";
    let Config { folders, options } = read(text).unwrap();
    let etc = Path::new("etc");
    let expected = [
        Folder::with_limit(etc.join("one"), 500 << 30),
        Folder::with_limit(etc.join("two\\three"), 2 << 40),
        Folder::new(etc.join("four")),
    ];
    assert_eq!(folders, expected);
    assert_eq!(options.largest_value, 10 << 20);
    assert_eq!(options.stream_memory, 1 << 30);
    assert_eq!(options.stream_buffer, 512 << 10);
    assert_eq!(options.cache_memory, 0);
    assert!(options.without_missing);
}

#[test]
fn what_is_not_given_is_normal() {
    let root = std::env::temp_dir();
    let text = format!("folders = [{{ path = '{}' }}]", root.display());
    let Config { folders, options } = read(&text).unwrap();
    // It is a whole path already, so it does not depend on where the file is.
    assert_eq!(folders, [Folder::new(root)]);
    assert_eq!(format!("{options:?}"), format!("{:?}", Options::default()));
}

#[test]
fn the_example_in_the_docs_has_the_normal_settings() {
    let docs = include_str!("../../../../docs/api.md");
    let (_, example) = docs.split_once("```toml").unwrap();
    let (example, _) = example.split_once("```").unwrap();
    let Config { folders, options } = read(example).unwrap();
    let limits: Vec<_> = folders.iter().map(|folder| folder.limit).collect();
    assert_eq!(limits, [Some(500 << 30), None]);
    assert_eq!(format!("{options:?}"), format!("{:?}", Options::default()));
}

#[test]
fn a_problem_says_where_it_is_and_what_to_write() {
    let size = "expected a whole number of KB, MB, GB or TB in quotes, like \"500 GB\"";
    for wrong in [
        "500",
        "\"500\"",
        "\"1.5 GB\"",
        "\"500 GiB\"",
        "\"-1 GB\"",
        "\"GB\"",
        "\"\"",
        "\"99999999 TB\"",
    ] {
        let text = format!("folders = [\n{{ path = \"a\", limit = {wrong} }}]");
        let problem = read(&text).unwrap_err();
        assert!(problem.starts_with(", line 2: invalid "), "{problem}");
        assert!(problem.ends_with(size), "{problem}");
    }
    let slash = "In a path, write / instead of \\.";
    for (text, line, part) in [
        ("", 1, "missing field `folders`"),
        ("folders = []\ncache = \"1 GB\"", 2, "unknown field `cache`"),
        (
            "folders = [\n\n{ path = \"a\", size = \"1 GB\" }]",
            3,
            "unknown field `size`",
        ),
        (
            "folders = [\n{ limit = \"5 GB\" }]",
            2,
            "missing field `path`",
        ),
        (
            "folders = [\"a\"]",
            1,
            "expected a folder like { path = \"D:/data\" }",
        ),
        (
            "folders = [\n{ path = \"a\" }]\ncache_memory = 1 GB",
            3,
            "quoted",
        ),
        ("folders = [\n{ path = \"D:\\data\" }]", 2, slash),
        ("folders = [\n{ path = \"D:\\new\" }]", 2, slash),
    ] {
        let problem = read(text).unwrap_err();
        assert!(
            problem.starts_with(&format!(", line {line}: ")),
            "{problem}"
        );
        assert!(problem.contains(part), "{problem}");
    }
}

#[test]
fn only_the_name_says_what_is_a_config_file() {
    for path in ["shop.toml", "etc/Shop.TOML"] {
        // It is not there, so nothing could be found out by looking.
        let problem = Config::at(Path::new(path)).unwrap_err().to_string();
        assert!(
            problem.starts_with(&format!("{path} could not be read: ")),
            "{problem}"
        );
    }
    for path in ["shop", "toml", ".toml", "shop.toml.d"] {
        let config = Config::at(Path::new(path)).unwrap();
        assert_eq!(config.folders, [Folder::new(path)]);
    }
}
