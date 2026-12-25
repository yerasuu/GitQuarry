use gitquarry_config::ConfigFile;
use serde::Deserialize;
use std::path::PathBuf;
use std::process::{Command, Stdio};

const FILE: ConfigFile = ConfigFile {
    env_var: "GQ_OV_TEST_CONFIG",
    local_name: "app.toml",
    global_name: "app.toml",
};

const OUT_ENV: &str = "GQ_OV_OUT";

#[derive(Debug, Deserialize)]
struct Sample {
    name: String,
    port: u16,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default)]
    debug: bool,
    nested: Nested,
}

#[derive(Debug, Deserialize)]
struct Nested {
    limit: u32,
}

const BASE: &str = "name = \"from-file\"\nport = 80\n[nested]\nlimit = 1\n";

/// Overrides read the process's environment and command line, which tests in
/// one binary share, so each case re-runs this test alone in a child process
/// with its own. Outside a child it does nothing.
#[test]
fn load_in_child() {
    let Some(out) = std::env::var_os(OUT_ENV) else {
        return;
    };
    let sets: Vec<String> = std::env::var("GQ_OV_SETS")
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let cli_config = std::env::var_os("GQ_OV_CLI_CONFIG").map(PathBuf::from);
    gitquarry_config::set_cli(FILE.env_var, cli_config, sets).unwrap();
    let result = FILE
        .resolve_path()
        .and_then(|path| FILE.load::<Sample>(&path, "unused"))
        .map_or_else(
            |e| format!("ERR {e:#}"),
            |s| {
                format!(
                    "name: {:?} port: {} hosts: {:?} debug: {} limit: {}",
                    s.name, s.port, s.hosts, s.debug, s.nested.limit
                )
            },
        );
    std::fs::write(out, result).unwrap();
}

struct Case {
    dir: tempfile::TempDir,
    env: Vec<(String, String)>,
    sets: Vec<&'static str>,
    cli_config: Option<PathBuf>,
}

impl Case {
    fn new(file: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.toml"), file).unwrap();
        Case {
            dir,
            env: Vec::new(),
            sets: Vec::new(),
            cli_config: None,
        }
    }

    fn env(mut self, name: &str, value: &str) -> Self {
        self.env.push((name.to_owned(), value.to_owned()));
        self
    }

    fn set(mut self, set: &'static str) -> Self {
        self.sets.push(set);
        self
    }

    fn run(&self) -> String {
        let out = self.dir.path().join("out");
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "overrides::load_in_child", "--test-threads=1"])
            .stdout(Stdio::null())
            .env(OUT_ENV, &out)
            .env(FILE.env_var, self.dir.path().join("app.toml"))
            .env("GQ_OV_SETS", self.sets.join("\n"));
        if let Some(path) = &self.cli_config {
            cmd.env("GQ_OV_CLI_CONFIG", path);
        }
        for (name, value) in &self.env {
            cmd.env(name, value);
        }
        assert!(cmd.status().unwrap().success());
        std::fs::read_to_string(out).unwrap()
    }
}

#[test]
fn an_environment_variable_overrides_a_file_key_and_a_nested_one() {
    let got = Case::new(BASE)
        .env("GQ_OV_TEST__NAME", "from-env")
        .env("GQ_OV_TEST__NESTED__LIMIT", "42")
        .run();
    assert!(got.contains("name: \"from-env\""), "{got}");
    assert!(got.contains("limit: 42"), "{got}");
    assert!(got.contains("port: 80"), "{got}");
}

#[test]
fn a_set_flag_wins_over_the_environment() {
    let got = Case::new(BASE)
        .env("GQ_OV_TEST__PORT", "81")
        .set("port=82")
        .set("nested.limit=7")
        .run();
    assert!(got.contains("port: 82"), "{got}");
    assert!(got.contains("limit: 7"), "{got}");
}

#[test]
fn values_are_toml_when_they_parse_and_strings_otherwise() {
    let got = Case::new(BASE)
        .env("GQ_OV_TEST__HOSTS", "[\"a.example\", \"b.example\"]")
        .env("GQ_OV_TEST__DEBUG", "true")
        .run();
    assert!(got.contains("hosts: [\"a.example\", \"b.example\"]"), "{got}");
    assert!(got.contains("debug: true"), "{got}");

    let got = Case::new(BASE).env("GQ_OV_TEST__NAME", "0.0.0.0:8080").run();
    assert!(got.contains("name: \"0.0.0.0:8080\""), "{got}");
}

#[test]
fn a_key_the_file_holds_as_a_string_stays_a_string() {
    let got = Case::new(BASE).env("GQ_OV_TEST__NAME", "1234").run();
    assert!(got.contains("name: \"1234\""), "{got}");
}

#[test]
fn a_path_through_a_non_table_is_refused() {
    let got = Case::new(BASE).set("name.sub=1").run();
    assert!(got.starts_with("ERR"), "{got}");
    assert!(got.contains("not a table"), "{got}");
}

#[test]
fn a_malformed_set_is_refused_when_recorded() {
    let err = gitquarry_config::set_cli("GQ_OV_NEVER_CONFIG", None, vec!["no-equals-sign".to_owned()]).unwrap_err();
    assert!(format!("{err:#}").contains("not key=value"));
    let err = gitquarry_config::set_cli("GQ_OV_NEVER_CONFIG", None, vec!["Bad Key=1".to_owned()]).unwrap_err();
    assert!(format!("{err:#}").contains("not a config key"));
}

#[test]
fn another_binarys_variables_are_not_applied() {
    let got = Case::new(BASE).env("GQ_OV_OTHER__NAME", "intruder").run();
    assert!(got.contains("name: \"from-file\""), "{got}");
}
