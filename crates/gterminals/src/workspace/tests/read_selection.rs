use uuid::Uuid;

use super::super::read_selection::existing_default;
use super::{DESTINATION, FOREIGN, HOME, LOCAL_MACHINE, PROJECT, fixture::Fixture};

const OTHER_PROJECT: &str = "00000000-0000-0000-0000-000000000e2f";
const OTHER_DEFAULT: &str = "a3110000-0000-4000-8000-00000000001e";

async fn seed_defaults(fixture: &Fixture) -> anyhow::Result<()> {
    fixture
        .seed(&format!(
            "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other project');
             UPDATE workspaces SET name = 'default', focused_project_id = '{PROJECT}'
                 WHERE id = '{HOME}';
             UPDATE workspaces SET default_project_id = '{PROJECT}'
                 WHERE id IN ('{DESTINATION}', '{FOREIGN}');
             INSERT INTO workspaces (id, machine_id, ref, name, default_project_id)
             VALUES ('{OTHER_DEFAULT}', '{LOCAL_MACHINE}', 23, 'Other default', '{OTHER_PROJECT}');"
        ))
        .await
}

#[tokio::test]
async fn workspace_read_selection_uses_the_signed_projects_local_default() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    seed_defaults(&fixture).await?;
    let local = LOCAL_MACHINE.parse()?;

    let selected = existing_default(&fixture.pool, local, Some(PROJECT.parse()?))
        .await
        .expect("a signed project default lookup succeeds");
    assert_eq!(selected, Some(DESTINATION.parse()?));
    assert_eq!(
        existing_default(&fixture.pool, local, Some(OTHER_PROJECT.parse()?)).await?,
        Some(OTHER_DEFAULT.parse()?)
    );
    Ok(())
}

#[tokio::test]
async fn workspace_read_selection_uses_only_local_projectless_scratch() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    seed_defaults(&fixture).await?;
    let local = LOCAL_MACHINE.parse()?;

    let scratch = existing_default(&fixture.pool, local, None)
        .await
        .expect("a node scratch workspace lookup succeeds");
    assert_eq!(scratch, Some(HOME.parse()?));

    fixture
        .seed(&format!(
            "UPDATE workspaces SET name = 'former-scratch' WHERE id = '{HOME}';
             UPDATE workspaces SET name = 'default', default_project_id = NULL
                 WHERE id = '{FOREIGN}';"
        ))
        .await?;
    assert_eq!(existing_default(&fixture.pool, local, None).await?, None);
    Ok(())
}

#[tokio::test]
async fn workspace_read_selection_does_not_write_or_fall_back_on_miss() -> anyhow::Result<()> {
    let fixture = Fixture::new().await?;
    seed_defaults(&fixture).await?;
    fixture
        .seed(&format!(
            "UPDATE workspaces SET default_project_id = NULL WHERE id = '{DESTINATION}';"
        ))
        .await?;
    let before = fixture.snapshot().await?;
    let local = LOCAL_MACHINE.parse()?;

    for project in [PROJECT.parse()?, Uuid::nil()] {
        let missing = existing_default(&fixture.pool, local, Some(project))
            .await
            .expect("a missing local project default is an ordinary absence");
        assert_eq!(missing, None);
    }
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}
