use crate::api::schema::{
    IntegrationInfo, IntegrationInfoV2, IntegrationInstallResult, IntegrationState,
    IntegrationStateV2, IntegrationUninstallResult, ResponseResult,
};
use crate::app::App;

use super::responses::{encode_error, encode_success};

fn legacy_integrations() -> Vec<IntegrationInfo> {
    crate::integration::integration_recommendations()
        .into_iter()
        .map(|recommendation| IntegrationInfo {
            target: recommendation.target,
            label: recommendation.label.to_owned(),
            command: recommendation.command.to_owned(),
            available: recommendation.available,
            state: match recommendation.state {
                crate::integration::IntegrationStatusKind::NotInstalled => {
                    IntegrationState::NotInstalled
                }
                crate::integration::IntegrationStatusKind::Current => IntegrationState::Current,
                crate::integration::IntegrationStatusKind::Outdated => IntegrationState::Outdated,
            },
        })
        .collect()
}

fn sanitized_codebuddy_reason(reason: Option<&str>) -> Option<String> {
    let reason = reason?;
    Some(if reason.contains("herdr-codebuddy-bridge") {
        "Remove herdr-codebuddy-bridge hooks first".into()
    } else {
        "CodeBuddy settings could not be read".into()
    })
}

fn codebuddy_info() -> IntegrationInfoV2 {
    use crate::integration::IntegrationStatusKind;
    let status = crate::integration::codebuddy::status();
    let state = match status.state {
        IntegrationStatusKind::Current => IntegrationStateV2::Current,
        IntegrationStatusKind::NotInstalled => IntegrationStateV2::NotInstalled,
        IntegrationStatusKind::Outdated => IntegrationStateV2::Outdated,
    };
    let reason = sanitized_codebuddy_reason(status.reason.as_deref());
    IntegrationInfoV2 {
        id: "codebuddy".into(),
        label: "CodeBuddy".into(),
        command: "codebuddy".into(),
        available: status.available,
        state,
        installable: reason.is_none() && status.available && state != IntegrationStateV2::Current,
        reason,
    }
}

impl App {
    pub(super) fn handle_integration_list(&self, id: String) -> String {
        encode_success(
            id,
            ResponseResult::IntegrationList {
                integrations: legacy_integrations(),
            },
        )
    }

    pub(super) fn handle_integration_list_v2(&self, id: String) -> String {
        let mut integrations = vec![codebuddy_info()];
        integrations.extend(
            legacy_integrations()
                .into_iter()
                .map(IntegrationInfoV2::from),
        );
        encode_success(id, ResponseResult::IntegrationListV2 { integrations })
    }

    pub(super) fn handle_integration_install_v2(&mut self, id: String, target: String) -> String {
        let result = if target == "codebuddy" {
            let info = codebuddy_info();
            if !info.installable {
                return encode_error(
                    id,
                    "integration_unavailable",
                    info.reason.unwrap_or_else(|| {
                        "CodeBuddy does not need installation or is unavailable".into()
                    }),
                );
            }
            crate::integration::codebuddy::install()
        } else {
            let Some(recommendation) = crate::integration::integration_recommendations()
                .into_iter()
                .find(|item| {
                    crate::integration::integration_target_label(item.target) == target
                        && item.needs_install()
                })
            else {
                return encode_error(
                    id,
                    "integration_unavailable",
                    "unknown or unavailable integration",
                );
            };
            crate::integration::install_target(recommendation.target)
        };
        let messages = match result {
            Ok(messages) => messages,
            Err(err) => return encode_error(id, "integration_install_failed", err.to_string()),
        };
        self.state.integration_recommendations = crate::integration::integration_recommendations();
        encode_success(
            id,
            ResponseResult::IntegrationInstallV2 {
                id: target,
                details: IntegrationInstallResult { messages },
            },
        )
    }

    pub(super) fn handle_integration_install(
        &mut self,
        id: String,
        params: crate::api::schema::IntegrationInstallParams,
    ) -> String {
        let target = params.target;
        let messages = match crate::integration::install_target(target) {
            Ok(messages) => messages,
            Err(err) => return encode_error(id, "integration_install_failed", err.to_string()),
        };
        self.state.integration_recommendations = crate::integration::integration_recommendations();

        encode_success(
            id,
            ResponseResult::IntegrationInstall {
                target,
                details: IntegrationInstallResult { messages },
            },
        )
    }

    pub(super) fn handle_integration_uninstall(
        &mut self,
        id: String,
        params: crate::api::schema::IntegrationUninstallParams,
    ) -> String {
        let target = params.target;
        let messages = match crate::integration::uninstall_target(target) {
            Ok(messages) => messages,
            Err(err) => return encode_error(id, "integration_uninstall_failed", err.to_string()),
        };
        self.state.integration_recommendations = crate::integration::integration_recommendations();

        encode_success(
            id,
            ResponseResult::IntegrationUninstall {
                target,
                details: IntegrationUninstallResult { messages },
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::path::PathBuf;

    use crate::api::schema::{
        ErrorResponse, IntegrationInstallV2Params, IntegrationStateV2, Method, Request,
        SuccessResponse,
    };

    use super::*;

    struct EnvGuard {
        name: &'static str,
        previous: Option<OsString>,
    }

    impl EnvGuard {
        fn set(name: &'static str, value: impl AsRef<OsStr>) -> Self {
            let previous = std::env::var_os(name);
            std::env::set_var(name, value);
            Self { name, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => std::env::set_var(self.name, value),
                None => std::env::remove_var(self.name),
            }
        }
    }

    struct CodebuddyFixture {
        _env: EnvGuard,
        base: PathBuf,
        dir: PathBuf,
    }

    impl CodebuddyFixture {
        fn new() -> Self {
            let base = std::env::temp_dir().join(format!(
                "herdr-api-codebuddy-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("system clock")
                    .as_nanos()
            ));
            let dir = base.join(".codebuddy");
            fs::create_dir_all(&dir).unwrap();
            let env = EnvGuard::set("CODEBUDDY_CONFIG_DIR", &dir);
            Self {
                _env: env,
                base,
                dir,
            }
        }

        fn settings_path(&self) -> PathBuf {
            self.dir.join("settings.json")
        }

        fn hook_path(&self) -> PathBuf {
            self.dir.join("hooks").join(if cfg!(windows) {
                "herdr-agent-session.ps1"
            } else {
                "herdr-agent-session.sh"
            })
        }

        fn reporter_path(&self) -> PathBuf {
            self.dir
                .join("herdr-codebuddy-bridge")
                .join("hooks")
                .join("herdr_agent_state.js")
        }
    }

    impl Drop for CodebuddyFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn test_app() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        )
    }

    fn response_result(response: &str) -> ResponseResult {
        serde_json::from_str::<SuccessResponse>(response)
            .expect("success response")
            .result
    }

    fn response_error(response: &str) -> ErrorResponse {
        serde_json::from_str::<ErrorResponse>(response).expect("error response")
    }

    #[test]
    fn integration_list_v1_excludes_codebuddy_and_v2_includes_it() {
        let _lock = crate::integration::integration_env_lock();
        let _fixture = CodebuddyFixture::new();
        let mut app = test_app();

        let v1 = app.handle_api_request(Request {
            id: "v1".into(),
            method: Method::IntegrationList(Default::default()),
        });
        let ResponseResult::IntegrationList { integrations } = response_result(&v1) else {
            panic!("expected v1 integration list");
        };
        assert!(integrations.iter().all(|item| {
            crate::integration::integration_target_label(item.target) != "codebuddy"
                && item.label != "CodeBuddy"
                && item.command != "codebuddy"
        }));

        let v2 = app.handle_api_request(Request {
            id: "v2".into(),
            method: Method::IntegrationListV2(Default::default()),
        });
        let ResponseResult::IntegrationListV2 { integrations } = response_result(&v2) else {
            panic!("expected v2 integration list");
        };
        let codebuddy = integrations
            .iter()
            .find(|item| item.id == "codebuddy")
            .expect("v2 list includes codebuddy");
        assert_eq!(codebuddy.label, "CodeBuddy");
        assert_eq!(codebuddy.command, "codebuddy");
        assert_eq!(codebuddy.state, IntegrationStateV2::NotInstalled);
        assert!(codebuddy.installable);
        assert!(codebuddy.reason.is_none());
    }

    #[test]
    fn integration_install_v2_refreshes_codebuddy_and_rejects_duplicate_install() {
        let _lock = crate::integration::integration_env_lock();
        let fixture = CodebuddyFixture::new();
        let mut app = test_app();
        let install_request = || Request {
            id: "install".into(),
            method: Method::IntegrationInstallV2(IntegrationInstallV2Params {
                id: "codebuddy".into(),
            }),
        };
        let installed = app.handle_api_request(install_request());
        assert!(matches!(response_result(&installed),
            ResponseResult::IntegrationInstallV2 { id, .. } if id == "codebuddy"
        ));
        assert!(fixture.hook_path().is_file());
        let settings = fs::read(fixture.settings_path()).unwrap();
        let refreshed = app.handle_api_request(Request {
            id: "refresh".into(),
            method: Method::IntegrationListV2(Default::default()),
        });
        let ResponseResult::IntegrationListV2 { integrations } = response_result(&refreshed) else {
            panic!("expected v2 integration list");
        };
        let target = integrations
            .iter()
            .find(|item| item.id == "codebuddy")
            .unwrap();
        assert_eq!(target.state, IntegrationStateV2::Current);
        assert!(!target.installable);
        let duplicate = app.handle_api_request(install_request());
        assert_eq!(
            response_error(&duplicate).error.code,
            "integration_unavailable"
        );
        assert_eq!(fs::read(fixture.settings_path()).unwrap(), settings);
    }

    #[test]
    fn integration_install_v2_unknown_id_fails_without_writes() {
        let _lock = crate::integration::integration_env_lock();
        let fixture = CodebuddyFixture::new();
        let settings = fixture.settings_path();
        fs::write(&settings, r#"{"theme":"dark"}"#).unwrap();
        let mut app = test_app();

        let response = app.handle_api_request(Request {
            id: "install".into(),
            method: Method::IntegrationInstallV2(IntegrationInstallV2Params {
                id: "unknown-target".into(),
            }),
        });
        let error = response_error(&response);
        assert_eq!(error.error.code, "integration_unavailable");
        assert_eq!(
            fs::read_to_string(&settings).unwrap(),
            r#"{"theme":"dark"}"#
        );
        assert!(!fixture.hook_path().exists());
        let entries: Vec<_> = fs::read_dir(&fixture.dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![OsString::from("settings.json")]);
    }

    #[test]
    fn integration_v2_sanitizes_and_consistently_disables_bridge_conflicts() {
        let _lock = crate::integration::integration_env_lock();
        let fixture = CodebuddyFixture::new();
        let bridge_command = format!("node \"{}\"", fixture.reporter_path().display());
        fs::write(
            fixture.settings_path(),
            serde_json::json!({
                "hooks": {"Stop": [{"hooks": [{"type": "command", "command": bridge_command}]}]}
            })
            .to_string(),
        )
        .unwrap();
        let mut app = test_app();

        let list = app.handle_api_request(Request {
            id: "list".into(),
            method: Method::IntegrationListV2(Default::default()),
        });
        let ResponseResult::IntegrationListV2 { integrations } = response_result(&list) else {
            panic!("expected v2 integration list");
        };
        let codebuddy = integrations
            .iter()
            .find(|item| item.id == "codebuddy")
            .expect("codebuddy entry");
        let reason = codebuddy.reason.clone().expect("conflict reason");
        assert!(!codebuddy.installable);
        assert!(reason.contains("herdr-codebuddy-bridge"));
        assert!(reason.len() <= 50);
        assert!(!reason.contains("herdr_agent_state.js"));
        assert!(!reason.contains(&fixture.dir.display().to_string()));
        assert!(!reason.contains("node"));

        let install = app.handle_api_request(Request {
            id: "install".into(),
            method: Method::IntegrationInstallV2(IntegrationInstallV2Params {
                id: "codebuddy".into(),
            }),
        });
        let error = response_error(&install);
        assert_eq!(error.error.code, "integration_unavailable");
        assert_eq!(error.error.message, reason);
        assert!(!fixture.hook_path().exists());

        fs::write(fixture.settings_path(), "{}").unwrap();
        let reporter = fixture.reporter_path();
        fs::create_dir_all(reporter.parent().unwrap()).unwrap();
        fs::write(&reporter, "// reporter").unwrap();

        let list = app.handle_api_request(Request {
            id: "list-reporter".into(),
            method: Method::IntegrationListV2(Default::default()),
        });
        let ResponseResult::IntegrationListV2 { integrations } = response_result(&list) else {
            panic!("expected v2 integration list");
        };
        let codebuddy = integrations
            .iter()
            .find(|item| item.id == "codebuddy")
            .expect("codebuddy entry");
        assert!(!codebuddy.installable);
        assert_eq!(codebuddy.reason.as_deref(), Some(reason.as_str()));
    }
}
