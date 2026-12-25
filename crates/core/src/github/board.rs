use super::*;

#[derive(Debug, PartialEq, Deserialize)]
pub struct ProjectSummary {
    pub number: u64,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusOption {
    pub id: String,
    pub name: String,
}

#[derive(Debug, PartialEq)]
pub struct ProjectItem {
    pub id: String,
    pub title: String,
    pub status: Option<String>,
    pub kind: String,
    pub number: Option<u64>,
    pub url: Option<String>,
    pub repository: Option<String>,
}

/// Projects のボード。列は「Status」フィールドの選択肢。
#[derive(Debug, PartialEq)]
pub struct ProjectBoard {
    pub id: String,
    pub number: u64,
    pub title: String,
    pub status_field: Option<String>,
    pub columns: Vec<StatusOption>,
    pub items: Vec<ProjectItem>,
}

fn project_owner(repo: &Repository) -> &str {
    repo.slug.split('/').nth(1).expect("validated repository")
}

pub(super) fn parse_projects(bytes: &[u8]) -> Result<Vec<ProjectSummary>, String> {
    #[derive(Deserialize)]
    struct List {
        pub(super) projects: Vec<ProjectSummary>,
    }
    Ok(json::<List>(bytes)?.projects)
}

pub(super) fn parse_board(view: &[u8], fields: &[u8], items: &[u8]) -> Result<ProjectBoard, String> {
    #[derive(Deserialize)]
    struct View {
        pub(super) id: String,
        pub(super) number: u64,
        pub(super) title: String,
    }
    #[derive(Deserialize)]
    struct Fields {
        fields: Vec<Field>,
    }
    #[derive(Deserialize)]
    struct Field {
        id: String,
        name: String,
        #[serde(default)]
        options: Vec<Opt>,
    }
    #[derive(Deserialize)]
    struct Opt {
        id: String,
        name: String,
    }
    #[derive(Deserialize)]
    struct Items {
        items: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        id: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        content: Option<Content>,
    }
    #[derive(Deserialize)]
    struct Content {
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        number: Option<u64>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        repository: Option<String>,
    }
    let view: View = json(view)?;
    let fields: Fields = json(fields)?;
    let items: Items = json(items)?;
    let status = fields
        .fields
        .into_iter()
        .find(|field| field.name == "Status" && !field.options.is_empty());
    let (status_field, columns) = match status {
        Some(field) => (
            Some(field.id),
            field
                .options
                .into_iter()
                .map(|option| StatusOption { id: option.id, name: option.name })
                .collect(),
        ),
        None => (None, Vec::new()),
    };
    Ok(ProjectBoard {
        id: view.id,
        number: view.number,
        title: view.title,
        status_field,
        columns,
        items: items
            .items
            .into_iter()
            .map(|item| {
                let content = item.content.unwrap_or(Content {
                    kind: String::new(),
                    number: None,
                    url: None,
                    repository: None,
                });
                ProjectItem {
                    id: item.id,
                    title: item.title,
                    status: item.status,
                    kind: content.kind,
                    number: content.number,
                    url: content.url,
                    repository: content.repository,
                }
            })
            .collect(),
    })
}

pub(super) fn read_projects(repo: &Repository, query: &Query) -> Result<Data, String> {
    let owner = project_owner(repo).to_owned();
    let call = |args: &[&str]| gh(repo, args.iter().map(|arg| (*arg).to_owned()).collect());
    match query {
        Query::Projects => Ok(Data::Projects(parse_projects(&call(&[
            "project", "list", "--owner", &owner, "--format", "json", "--limit", "30",
        ])?)?)),
        Query::Project(number) => {
            let number = number.to_string();
            let view = call(&["project", "view", &number, "--owner", &owner, "--format", "json"])?;
            let fields = call(&[
                "project", "field-list", &number, "--owner", &owner, "--format", "json", "--limit", "50",
            ])?;
            let items = call(&[
                "project", "item-list", &number, "--owner", &owner, "--format", "json", "--limit", "100",
            ])?;
            Ok(Data::Project(parse_board(&view, &fields, &items)?))
        }
        _ => unreachable!("Projects queries only"),
    }
}

/// カードを別の列へ動かす。
pub fn move_project_item(
    repo: &Repository,
    project_id: &str,
    field_id: &str,
    item: &str,
    option_id: &str,
) -> Result<(), String> {
    gh(
        repo,
        [
            "project", "item-edit", "--id", item, "--project-id", project_id, "--field-id", field_id,
            "--single-select-option-id", option_id,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
    )
    .map(drop)
}
