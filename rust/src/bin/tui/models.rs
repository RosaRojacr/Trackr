use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub struct Model {
    pub selector: String,
    pub name: String,
}

#[derive(Deserialize)]
pub(super) struct Catalog {
    pub models: Vec<Model>,
}
