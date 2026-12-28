//! Test-only private resolver client. Each invocation runs in its own
//! isolated file store. Its only output is a typed, non-secret outcome.
#[tokio::main(flavor = "current_thread")]
async fn main() {
    use agentenv::config::{CredentialDef, CredentialUsage, Provider};
    use agentenv::credential::resolver::{resolve_detailed, ResolutionStage, ResolveError};
    use std::path::PathBuf;

    assert!(
        cfg!(debug_assertions)
            && std::env::var_os("AGENTENV_TEST_KEYCHAIN").is_some_and(|p| !p.is_empty())
    );
    let mut args = std::env::args_os().skip(1);
    let cli = PathBuf::from(args.next().unwrap());
    let slot = args.next().unwrap().into_string().unwrap();
    let size: usize = args.next().unwrap().into_string().unwrap().parse().unwrap();
    assert!(matches!(slot.as_str(), "admin" | "deploy"));
    let definition = CredentialDef {
        name: slot.clone(),
        description: "Synthetic test credential.".into(),
        provider: Provider::Vault { slot },
        usages: vec![CredentialUsage::Sudo],
        inject_as: None,
        policy: Default::default(),
    };
    match resolve_detailed(
        &cli,
        &definition,
        ResolutionStage::Sudo,
        255,
        std::time::Duration::from_secs(15),
    )
    .await
    {
        Ok(secret) => {
            assert!(
                secret.validate_authentication(size).is_ok()
                    && secret.validate_authentication(size - 1).is_err()
            );
            println!("null");
        }
        Err(ResolveError::Vault(reason)) => println!("{}", serde_json::to_string(&reason).unwrap()),
        Err(error) => panic!("unexpected resolver diagnostic {error}"),
    }
}
