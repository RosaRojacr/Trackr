use std::{sync::mpsc::Sender, thread};

use serde::Deserialize;

#[derive(Clone, Debug)]
pub struct Model {
    pub selector: String,
    pub name: String,
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<Entry>,
}
#[derive(Deserialize)]
struct Entry {
    selector: String,
    name: String,
}

pub fn discover(sender: Sender<super::network::Update>) {
    thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "Could not start Oh My Pi model discovery.".to_owned())
            .and_then(|runtime| runtime.block_on(load()));
        let _ = sender.send(super::network::Update::Models(result));
    });
}

async fn load() -> Result<Vec<Model>, String> {
    let value = herdr_trackr::model_catalog::discover(None).await?;
    let catalog: Catalog = serde_json::from_value(value)
        .map_err(|_| "Oh My Pi returned an invalid model list.".to_owned())?;
    Ok(catalog
        .models
        .into_iter()
        .map(|entry| Model {
            selector: entry.selector,
            name: entry.name,
        })
        .collect())
}
