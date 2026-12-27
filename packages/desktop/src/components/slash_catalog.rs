use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
pub struct SlashCommandItem {
    pub name: String,
    pub description: String,
    pub hint: String,
}

pub fn commands() -> Vec<SlashCommandItem> {
    for (k, v) in crate::bundled_assets_vec() {
        if k == "slash_commands.json" {
            if let Ok(list) = serde_json::from_str::<Vec<SlashCommandItem>>(v) {
                return list;
            }
        }
    }
    Vec::new()
}
