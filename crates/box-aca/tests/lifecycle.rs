use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use ws_box::{BoxRuntime, BoxSpec};
use ws_box_aca::{
    box_id_of, create_aca_runtime, credential_for, AcaBoxSettings, AcaClient, AcaRuntime,
    AcaRuntimeOptions, RestClient,
};

async fn ensure_absent(client: &RestClient, box_id: &str) -> Result<(), String> {
    if !client
        .list_sandboxes(&[("workspaces-box", box_id)])
        .await
        .map_err(|e| e.message)?
        .is_empty()
        || client
            .list_snapshots()
            .await
            .map_err(|e| e.message)?
            .iter()
            .any(|snapshot| {
                snapshot
                    .labels
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&snapshot.id)
                    .starts_with(&format!("{box_id}-"))
            })
    {
        return Err(format!("destroy left resources for {box_id}"));
    }
    Ok(())
}

async fn lifecycle(
    runtime: &AcaRuntime,
    client: &RestClient,
    spec: BoxSpec,
    box_id: &str,
) -> Result<(), String> {
    let running = runtime.create(spec).await?;
    let sandboxes = client
        .list_sandboxes(&[("workspaces-box", box_id)])
        .await
        .map_err(|e| e.message)?;
    if sandboxes.len() != 1
        || sandboxes[0].labels.get("project").and_then(Value::as_str) != Some("workspaces")
    {
        return Err(format!("expected one owned sandbox, got {sandboxes:?}"));
    }

    let hibernated = runtime.hibernate(&running).await?;
    let snapshot_id = hibernated
        .split('/')
        .nth(2)
        .ok_or("hibernate returned an invalid ref")?;
    client
        .get_snapshot(snapshot_id)
        .await
        .map_err(|e| e.message)?;
    if !client
        .list_sandboxes(&[("workspaces-box", box_id)])
        .await
        .map_err(|e| e.message)?
        .is_empty()
    {
        return Err("hibernate left a sandbox running".into());
    }

    let resumed = runtime.resume(&hibernated).await?;
    if client
        .list_sandboxes(&[("workspaces-box", box_id)])
        .await
        .map_err(|e| e.message)?
        .len()
        != 1
    {
        return Err("resume did not create exactly one sandbox".into());
    }
    // A resumed box must retain its recovery snapshot until a replacement is published.
    client
        .get_snapshot(snapshot_id)
        .await
        .map_err(|e| e.message)?;
    let hibernated_again = runtime.hibernate(&resumed).await?;
    match client.get_snapshot(snapshot_id).await {
        Err(e) if e.status == Some(404) => {}
        other => {
            return Err(format!(
                "old recovery snapshot was not collected: {other:?}"
            ))
        }
    }
    let running_again = runtime.resume(&hibernated_again).await?;
    runtime.destroy(&running_again).await?;
    ensure_absent(client, box_id).await?;
    runtime.destroy(&running_again).await?;
    ensure_absent(client, box_id).await
}

#[tokio::test]
async fn real_aca_lifecycle() -> Result<(), String> {
    if std::env::var("WORKSPACES_ACA_TESTS").as_deref() != Ok("1") {
        eprintln!("skipped real ACA lifecycle; set WORKSPACES_ACA_TESTS=1 to opt in");
        return Ok(());
    }
    let path = std::env::var("WORKSPACES_ACA_TEST_SETTINGS")
        .map_err(|_| "WORKSPACES_ACA_TEST_SETTINGS must point to a box settings JSON file")?;
    let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut settings =
        AcaBoxSettings::parse(&serde_json::from_str(&raw).map_err(|e| e.to_string())?)?;
    // Never start an agent against an existing service or use real workspace tokens.
    settings.command = vec![
        "/bin/sh".into(),
        "-c".into(),
        "while :; do sleep 60; done".into(),
    ];
    settings.auto_delete_seconds = 3600;
    let client = Arc::new(RestClient::new(
        &settings,
        credential_for(settings.client_id.clone()),
        Duration::from_millis(250),
    ));
    let runtime = create_aca_runtime(AcaRuntimeOptions::new(settings.clone(), client.clone()));
    let key = format!("lifecycle-{:016x}", rand::random::<u64>());
    let box_id = box_id_of("aca-integration", &key);
    // Destroy locates resources by this unique box id, even if create never returns a ref.
    let cleanup_ref = format!("sandbox/{box_id}/cleanup");
    eprintln!(
        "ACA lifecycle fixture: group={}, workspaces-box={box_id}; cleanup also removes snapshots named {box_id}-*",
        settings.sandbox_group
    );
    let spec = BoxSpec {
        namespace: "aca-integration".into(),
        key,
        image: settings.image,
        env: [(
            "WORKSPACES_URL".into(),
            "https://aca-lifecycle.invalid".into(),
        )]
        .into(),
    };
    let result = tokio::time::timeout(
        Duration::from_secs(900),
        lifecycle(&runtime, &client, spec, &box_id),
    )
    .await
    .unwrap_or_else(|_| Err("ACA lifecycle timed out after 15 minutes".into()));

    // Always clean up before reporting a lifecycle failure, including a failed create/resume.
    let cleanup = tokio::time::timeout(Duration::from_secs(300), runtime.destroy(&cleanup_ref))
        .await
        .unwrap_or_else(|_| Err("ACA cleanup timed out after 5 minutes".into()));
    match (result, cleanup) {
        (Err(e), cleanup) => Err(format!("ACA lifecycle failed: {e}; cleanup: {cleanup:?}")),
        (Ok(()), Err(e)) => Err(format!("ACA cleanup failed: {e}")),
        (Ok(()), Ok(())) => Ok(()),
    }
}
