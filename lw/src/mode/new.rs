use std::{
    fs,
    io::{self, IsTerminal},
    path::PathBuf,
};

use anyhow::{Result, bail};
use clap::Args;
use inquire::{Text, validator::Validation};
use shared::{slug::Slug, user_config};

use super::{config::parse_mode_id, types::write_type_stubs};

#[derive(Args)]
pub struct NewArgs {
    /// The mode's name, as players see it. Prompted for if left out.
    #[arg(long)]
    name: Option<String>,
    /// Who made it. Defaults to the author you last gave.
    #[arg(long)]
    author: Option<String>,
    /// The mode's id, which players' settings and saved progress follow. Defaults to one made
    /// from the author and name.
    #[arg(long)]
    id: Option<String>,
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// What `lw mode new` writes the project with, once each part is prompted for or defaulted.
struct Answers {
    name: String,
    author: Option<String>,
    id: Slug,
}

/// Prompts for whatever the flags leave out, like other project generators. A flag skips its
/// prompt. Without a terminal there's nothing to prompt with: a missing `--name` is an error and
/// the rest take their defaults.
fn answers(args: NewArgs) -> Result<Answers> {
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let remembered = user_config::default_author();

    let name = match args.name {
        Some(name) => name,
        None if interactive => Text::new("Name:")
            .with_validator(|text: &str| {
                Ok(if text.trim().is_empty() {
                    Validation::Invalid("The mode needs a name".into())
                } else {
                    Validation::Valid
                })
            })
            .prompt()?,
        None => bail!("--name is required when not run in a terminal"),
    };
    let name = name.trim().to_string();
    if name.is_empty() {
        bail!("The mode needs a name");
    }

    let author = match args.author {
        Some(author) => author,
        None if interactive => {
            let mut prompt = Text::new("Author:");
            if let Some(remembered) = remembered.as_deref() {
                prompt = prompt.with_default(remembered);
            }
            prompt.prompt()?
        }
        None => remembered.unwrap_or_default(),
    };
    let author = Some(author.trim().to_string()).filter(|a| !a.is_empty());

    let derived = Slug::derive(author.as_deref(), &name);
    let id = match args.id {
        Some(id) => parse_mode_id(id.trim(), false)?,
        None if interactive => {
            let id = Text::new("Id:")
                .with_default(derived.as_str())
                .with_help_message(
                    "Players' settings and saved progress follow this id. Changing it later \
                     starts them fresh.",
                )
                .with_validator(|text: &str| {
                    Ok(match parse_mode_id(text.trim(), false) {
                        Ok(_) => Validation::Valid,
                        Err(error) => Validation::Invalid(error.to_string().into()),
                    })
                })
                .prompt()?;
            parse_mode_id(id.trim(), false)?
        }
        None => derived,
    };

    Ok(Answers { name, author, id })
}

pub fn create_new_mode(args: NewArgs) -> Result<()> {
    let Answers { name, author, id } = answers(args)?;

    let base_path = PathBuf::from(&name);
    if base_path.exists() {
        bail!("Directory '{}' already exists", name);
    }

    if let Some(author) = author.as_deref() {
        if let Err(error) = user_config::set_default_author(author) {
            eprintln!("Couldn't remember the author for next time: {error:#}");
        }
    }

    fs::create_dir_all(base_path.join("src"))?;

    let escaped_name = json_escape(&name);
    let escaped_author = json_escape(author.as_deref().unwrap_or_default());

    let config_content = format!(
        r#"{{
  "$schema": "https://lewdware.net/reference/config.schema.json",
  // Players' settings and saved progress follow this id. Changing it starts them fresh.
  "id": "{id}",
  // Whether players' settings and saved progress are kept separately for each pack this mode
  // runs with ("pack"), or shared across all of them ("global").
  "scope": "pack",
  "name": "{escaped_name}",
  "description": "",
  "version": "0.1.0",
  "author": "{escaped_author}",
  "include": ["src"],
  "entrypoint": "src/main.lua",
  "options": {{}}
}}"#
    );
    fs::write(base_path.join("config.jsonc"), config_content)?;

    let lua_content = r#"lewdware.every(1000, function()
    local media = lewdware.media.random({ type = {"image", "video"} });
    if media then
        if media.type == "image" then
            lewdware.popup.image(media)
        elseif media.type == "video" then
            lewdware.popup.video(media)
        end
    end
end)
"#;
    fs::write(base_path.join("src/main.lua"), lua_content)?;

    write_type_stubs(&base_path)?;

    let luarc_content = r#"{
  "$schema": "https://raw.githubusercontent.com/LuaLS/vscode-lua/master/setting/schema.json",
  "runtime.version": "Lua 5.5",
  "workspace.library": ["src", ".types/lewdware.d.lua"],
  "diagnostics.globals": ["lewdware"],
  "hint.awaitPropagate": true
}"#;
    fs::write(base_path.join(".luarc.json"), luarc_content)?;

    fs::write(base_path.join(".gitignore"), "build\n.types\n")?;

    println!("Mode '{}' created successfully, with the id {id}.", name);

    Ok(())
}
