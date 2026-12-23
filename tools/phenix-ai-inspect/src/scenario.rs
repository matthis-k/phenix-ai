//! A scenario file: how Phenix AI starts, what it is asked and what must hold.
use crate::session::{Session, Start, Step};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub version: u32,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub start: Start,
    pub steps: Vec<Step>,
}

pub struct Report {
    pub passed: bool,
    pub log: String,
}

pub fn valid_name(name: &str) -> bool {
    name.len() <= 80
        && name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

impl Scenario {
    pub fn check(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!("unsupported scenario version {}", self.version));
        }
        if !valid_name(&self.name) {
            return Err(format!(
                "`{}` is not a scenario name; use for example permission-denied",
                self.name
            ));
        }
        if !self.steps.iter().any(|step| matches!(step, Step::Expect { .. })) {
            return Err("a scenario needs an expectation, or it cannot fail".into());
        }
        Ok(())
    }

    /// One step per line, so that a review shows which step changed.
    pub fn to_file(&self) -> Result<String, serde_json::Error> {
        let mut lines = vec![
            format!("  \"version\": {},", self.version),
            format!("  \"name\": {},", serde_json::to_string(&self.name)?),
            format!("  \"description\": {},", serde_json::to_string(&self.description)?),
            format!("  \"start\": {},", serde_json::to_string(&self.start)?),
        ];
        let steps = self
            .steps
            .iter()
            .map(|step| Ok(format!("    {}", serde_json::to_string(step)?)))
            .collect::<Result<Vec<_>, serde_json::Error>>()?;
        lines.push(format!("  \"steps\": [\n{}\n  ]", steps.join(",\n")));
        Ok(format!("{{\n{}\n}}\n", lines.join("\n")))
    }

    pub async fn play(&self, agent: &Path) -> Report {
        let mut log = Vec::new();
        let result = self.play_steps(agent, &mut log).await;
        let last = match &result {
            Ok(checks) => format!("scenario/{}: {checks} expectations met", self.name),
            Err(error) => format!("scenario/{}: FAIL: {error}", self.name),
        };
        log.push(last);
        Report {
            passed: result.is_ok(),
            log: log.join("\n"),
        }
    }

    async fn play_steps(&self, agent: &Path, log: &mut Vec<String>) -> Result<usize, String> {
        self.check()?;
        let mut session = Session::start(agent, self.start.clone()).await?;
        let mut checks = 0;
        for (index, step) in self.steps.iter().enumerate() {
            let label = format!("step {} {}", index + 1, step.label());
            if let Err(error) = session.run(step).await.and_then(|met| met) {
                return Err(format!("{label}: {error}\n{:#}", session.state()));
            }
            checks += usize::from(matches!(step, Step::Expect { .. }));
            log.push(format!("scenario/{}: {label}: PASS", self.name));
        }
        Ok(checks)
    }
}

pub async fn play_file(agent: &Path, path: &Path) -> Report {
    let read = std::fs::read_to_string(path)
        .map_err(|error| error.to_string())
        .and_then(|text| serde_json::from_str::<Scenario>(&text).map_err(|error| error.to_string()));
    match read {
        Ok(scenario) => scenario.play(agent).await,
        Err(error) => Report {
            passed: false,
            log: format!("{}: FAIL: {error}", path.display()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scenario(steps: serde_json::Value) -> Result<Scenario, String> {
        let value = json!({"version": 1, "name": "a", "description": "x \"y\"\n", "start": {"profile": "advanced", "files": {"a": "b"}}, "steps": steps});
        let scenario: Scenario = serde_json::from_value(value).map_err(|error| error.to_string())?;
        scenario.check().map(|()| scenario)
    }

    #[test]
    fn a_written_scenario_reads_back_unchanged() {
        let scenario = scenario(json!([
            {"do": "prompt", "text": "read", "permission": "allow", "note": "n"},
            {"do": "restart"},
            {"do": "expect", "state": {"stop": "end_turn"}},
        ]))
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Scenario>(&scenario.to_file().unwrap()).unwrap(),
            scenario
        );
    }

    #[test]
    fn misspellings_and_untestable_scenarios_are_refused() {
        let expect = json!({"do": "expect", "state": {"stop": "end_turn"}});
        for steps in [
            json!([]),
            json!([{"do": "prompt", "text": "a"}]),
            json!([{"do": "prompt", "text": "a", "permision": "allow"}, expect]),
            json!([{"do": "promt", "text": "a"}, expect]),
        ] {
            assert!(scenario(steps.clone()).is_err(), "{steps}");
        }
    }

    #[test]
    fn names_are_file_names() {
        assert!(valid_name("permission-denied-2"));
        for bad in ["", "..", "../a", "A", "a--b", "a.json"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }
}
