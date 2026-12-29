//! Which GitHub repository each project reads, and which checkout serves a
//! reference (`PullRequestService.ts` `readWorkspaceProjects` and
//! `requireProject`). GitHub is the only code host.

use serde_json::{Value, json};

use crate::{repo_identity, state::AppState, storage::Store};

#[derive(Debug, Clone)]
#[allow(dead_code)] // The title and folder are read by listings.
pub(crate) struct Project {
    pub id: String,
    pub title: String,
    pub workspace_root: String,
    pub host: String,
    pub repository: String,
}

/// The project records, newest last, with every tracked folder of each.
fn folders(state: &AppState, project_id: Option<&str>) -> rusqlite::Result<Vec<(Value, String)>> {
    let Some(db_path) = state.db_path.as_deref() else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for project in Store::open(db_path)?.read_projects()? {
        if project_id.is_some_and(|wanted| project["id"] != wanted) {
            continue;
        }
        let tracked = project["trackedFolders"].as_array().cloned();
        let root = project["workspaceRoot"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        found.push((project.clone(), root));
        for folder in tracked.unwrap_or_default() {
            if let Some(path) = folder["path"].as_str() {
                found.push((project.clone(), path.to_string()));
            }
        }
    }
    Ok(found)
}

/// Every GitHub repository the projects hold, one checkout each.
pub(crate) fn list(
    state: &AppState,
    project_id: Option<&str>,
    host: Option<&str>,
) -> rusqlite::Result<Vec<Project>> {
    among(state, project_id, None, host)
}

/// `list`, limited to the projects in `project_ids` when given.
pub(crate) fn among(
    state: &AppState,
    project_id: Option<&str>,
    project_ids: Option<&[&str]>,
    host: Option<&str>,
) -> rusqlite::Result<Vec<Project>> {
    let mut projects: Vec<Project> = Vec::new();
    for (record, folder) in folders(state, project_id)? {
        if project_ids.is_some_and(|ids| !ids.iter().any(|id| record["id"] == *id)) {
            continue;
        }
        let Some(identity) = repo_identity::resolve(state, &folder) else {
            continue;
        };
        let Some(repository) = identity.display_name.clone() else {
            continue;
        };
        if !identity.github || host.is_some_and(|host| identity.host() != host.to_lowercase()) {
            continue;
        }
        let found = Project {
            id: record["id"].as_str().unwrap_or_default().to_string(),
            title: record["title"].as_str().unwrap_or_default().to_string(),
            workspace_root: folder,
            host: identity.host().to_string(),
            repository,
        };
        if !projects.iter().any(|existing| {
            existing.host == found.host
                && existing.repository.eq_ignore_ascii_case(&found.repository)
        }) {
            projects.push(found);
        }
    }
    Ok(projects)
}

/// Every project's GitHub repositories, as `(project, host, repository)`.
pub(crate) fn holders(state: &AppState) -> rusqlite::Result<Vec<(String, String, String)>> {
    Ok(folders(state, None)?
        .into_iter()
        .filter_map(|(record, folder)| {
            let identity = repo_identity::resolve(state, &folder)?;
            Some((
                record["id"].as_str()?.to_string(),
                identity.host().to_string(),
                identity.display_name.clone().filter(|_| identity.github)?,
            ))
        })
        .collect())
}

/// A host with projects on it that this server cannot browse.
pub(crate) struct OtherHost {
    pub host: String,
    pub kind: &'static str,
    /// The first such project and its repository there.
    pub repositories: Vec<String>,
}

/// The hosts of the projects' repositories that are not GitHub.
pub(crate) fn other_hosts(
    state: &AppState,
    project_id: Option<&str>,
    project_ids: Option<&[&str]>,
    host: Option<&str>,
) -> rusqlite::Result<Vec<OtherHost>> {
    let mut hosts: Vec<OtherHost> = Vec::new();
    for (record, folder) in folders(state, project_id)? {
        if project_ids.is_some_and(|ids| !ids.iter().any(|id| record["id"] == *id)) {
            continue;
        }
        let Some(identity) = repo_identity::resolve(state, &folder) else {
            continue;
        };
        let Some(repository) = identity.display_name.clone() else {
            continue;
        };
        if identity.github || host.is_some_and(|host| identity.host() != host.to_lowercase()) {
            continue;
        }
        let at = identity.host().to_string();
        let repository = repository.to_lowercase();
        match hosts.iter_mut().find(|found| found.host == at) {
            Some(found) if found.repositories.contains(&repository) => {}
            Some(found) => found.repositories.push(repository),
            None => hosts.push(OtherHost {
                kind: repo_identity::other_forge(&identity.remote_url).unwrap_or("unknown"),
                host: at,
                repositories: vec![repository],
            }),
        }
    }
    Ok(hosts)
}

pub(crate) fn unavailable(extra: &[(&str, &str)]) -> Value {
    let mut error =
        json!({"_tag": "PullRequestUnavailableError", "reason": "provider-unsupported"});
    for (name, value) in extra {
        error[*name] = json!(value);
    }
    error
}

/// The named project's own repository when it is the one the reference means,
/// on any host.
pub(crate) fn holds(state: &AppState, reference: &Value) -> Option<Project> {
    let repository = reference["repository"].as_str().unwrap_or_default().trim();
    let project_id = reference["projectId"].as_str().unwrap_or_default();
    let host = reference["host"]
        .as_str()
        .map(|host| host.trim().to_lowercase());
    folders(state, Some(project_id))
        .ok()?
        .into_iter()
        .find_map(|(record, folder)| {
            let identity = repo_identity::resolve(state, &folder)?;
            let found = identity.display_name.clone()?;
            (found.eq_ignore_ascii_case(repository)
                && host.as_ref().is_none_or(|host| host == identity.host()))
            .then(|| Project {
                id: record["id"].as_str().unwrap_or_default().to_string(),
                title: record["title"].as_str().unwrap_or_default().to_string(),
                workspace_root: folder,
                host: identity.host().to_string(),
                repository: found,
            })
        })
}

/// The checkout that serves a reference, with the repository the reference names.
pub(crate) fn require(state: &AppState, reference: &Value) -> Result<Project, Value> {
    let project_id = reference["projectId"].as_str().unwrap_or_default();
    let repository = reference["repository"].as_str().unwrap_or_default().trim();
    let host = reference["host"]
        .as_str()
        .map(|host| host.trim().to_lowercase());
    let read = |project_id, host: Option<&str>| {
        list(state, project_id, host).map_err(|_| {
            json!({"_tag": "PullRequestOperationError", "operation": "listProjects",
                   "detail": "The project list could not be read."})
        })
    };
    let own = read(Some(project_id), None)?;
    if let Some(found) = own.iter().find(|candidate| {
        candidate.repository.eq_ignore_ascii_case(repository)
            && host.as_ref().is_none_or(|host| *host == candidate.host)
    }) {
        return Ok(found.clone());
    }
    let Some(host) = host else {
        return Err(if own.is_empty() {
            unavailable(&[])
        } else {
            json!({"_tag": "PullRequestOperationError", "operation": "resolveRepository",
                   "detail": "The change request does not belong to the selected project."})
        });
    };
    // Any repository on a host is readable through a checkout of that host.
    let on_host = read(None, Some(&host))?;
    let route = on_host
        .iter()
        .find(|candidate| candidate.repository.eq_ignore_ascii_case(repository))
        .or_else(|| on_host.first());
    if let Some(route) = route {
        let mut route = route.clone();
        if !route.repository.eq_ignore_ascii_case(repository) {
            route.repository = repository.to_string();
        }
        return Ok(route);
    }
    // github.com is also readable without a checkout of it.
    if host == "github.com"
        && let Some((record, folder)) = folders(state, Some(project_id))
            .ok()
            .and_then(|found| found.into_iter().next())
    {
        return Ok(Project {
            id: record["id"].as_str().unwrap_or_default().to_string(),
            title: record["title"].as_str().unwrap_or_default().to_string(),
            workspace_root: folder,
            host,
            repository: repository.to_string(),
        });
    }
    Err(unavailable(&[]))
}
