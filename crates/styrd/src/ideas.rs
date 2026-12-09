use super::{BusMsg, Daemon, pipeline};
use crate::store::Store;
use anyhow::{Result, ensure};
use std::path::Path;
use styr_core::phone::{Idea, ServerMsg};

const MAX_PROJECT_IDEAS: usize = 30;
const MAX_CONTEXT_CHARS: usize = 500;
const HEADING: &str = "Ideas the user noted for this project, for later. Background only: don't start on one unless the user asks (they may say \"idea 3\"). When you've finished one they asked for, run `styr ideas done <number>`.";

/// Ideas are per repo: a folder inside a git repo (`.git` there or above, a dir or a
/// worktree's file) stands for the repo's root. Elsewhere the folder itself.
fn repo_root(folder: &Path) -> &Path {
    folder
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(folder)
}

fn ideas_for(store: &Store, cwd: &Path) -> Result<Vec<Idea>> {
    Ok(store
        .ideas()?
        .into_iter()
        .filter(|idea| cwd.starts_with(&idea.folder))
        .take(MAX_PROJECT_IDEAS)
        .collect())
}

impl Daemon {
    pub(crate) fn ideas_message(&self) -> Result<ServerMsg> {
        let mut ideas = self.lock().store.ideas()?;
        let tries = self.idea_tries();
        for idea in &mut ideas {
            idea.tried = tries.get(&idea.id).cloned();
        }
        Ok(ServerMsg::Ideas { ideas })
    }

    pub(crate) fn save_idea(&self, mut idea: Idea) -> Result<()> {
        let folder = pipeline::folder(Path::new(&idea.folder))?;
        idea.folder = repo_root(&folder).to_string_lossy().into_owned();
        if self.lock().store.save_idea(&idea)? {
            let _ = self.bus.send(BusMsg::IdeasChanged);
        }
        Ok(())
    }

    pub(crate) fn delete_idea(&self, id: &str) -> Result<()> {
        if self.lock().store.delete_idea(id)? {
            let _ = self.bus.send(BusMsg::IdeasChanged);
        }
        Ok(())
    }

    pub(super) fn ideas_for(&self, cwd: &Path) -> Result<Vec<Idea>> {
        let cwd = pipeline::folder(cwd)?;
        ideas_for(&self.lock().store, &cwd)
    }

    pub(super) fn complete_idea(&self, cwd: &Path, idea: &str) -> Result<()> {
        let cwd = pipeline::folder(cwd)?;
        let mut g = self.lock();
        let id = match idea.parse::<usize>() {
            Ok(number) => {
                let mut ideas = ideas_for(&g.store, &cwd)?;
                ensure!(
                    number > 0 && number <= ideas.len(),
                    "no idea numbered {number} for this folder"
                );
                ideas.swap_remove(number - 1).id
            }
            Err(_) => idea.to_owned(),
        };
        ensure!(g.store.delete_idea(&id)?, "unknown idea {id}");
        drop(g);
        let _ = self.bus.send(BusMsg::IdeasChanged);
        Ok(())
    }

    pub(super) fn idea_context(&self, cwd: &Path) -> Result<Option<String>> {
        let ideas = self.ideas_for(cwd)?;
        if ideas.is_empty() {
            return Ok(None);
        }
        let mut context = format!("{HEADING}\n");
        for (index, idea) in ideas.iter().enumerate() {
            let text: String = idea.text.trim().chars().take(MAX_CONTEXT_CHARS).collect();
            let text = text.replace('\n', "\n   ");
            context.push_str(&format!("\n{}. {text}", index + 1));
        }
        Ok(Some(context))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_in_a_repo_stands_for_its_root() {
        let base = std::env::temp_dir().join(format!("styr-ideas-root-{}", std::process::id()));
        let src = base.join("repo/src/deep");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(base.join("repo/.git")).unwrap();
        std::fs::create_dir_all(base.join("plain/sub")).unwrap();
        assert_eq!(repo_root(&src), base.join("repo"));
        assert_eq!(repo_root(&base.join("repo")), base.join("repo"));
        assert_eq!(repo_root(&base.join("plain/sub")), base.join("plain/sub"));

        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.save_idea(idea(&src.to_string_lossy(), "from a subfolder", 1))
            .unwrap();
        let saved = d.lock().store.ideas().unwrap();
        let root = pipeline::folder(&base.join("repo")).unwrap();
        assert_eq!(saved[0].folder, root.to_string_lossy());
        assert_eq!(d.ideas_for(&root.join("other")).unwrap().len(), 1);
        std::fs::remove_dir_all(&base).unwrap();
    }

    fn idea(folder: &str, text: &str, time: i64) -> Idea {
        Idea {
            id: time.to_string(),
            folder: folder.into(),
            text: text.into(),
            created_ms: time,
            tried: None,
        }
    }

    #[tokio::test]
    async fn numbering_is_oldest_first_for_the_folder_and_ancestors() {
        use styr_core::ipc::{Request, Response};

        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let cwd = Path::new("/projects/repo/src");
        for idea in [
            idea("/projects/repo", "from repo", 3),
            idea("/projects/repo-other", "wrong project", 2),
            idea("/projects/repo/src", "from src", 4),
            idea("/projects/repo/src/child", "wrong depth", 5),
            idea("/projects", "from parent", 1),
        ] {
            d.save_idea(idea).unwrap();
        }

        let Response::Ideas { ideas } = d.handle(Request::IdeasFor { cwd: cwd.into() }).await
        else {
            panic!("expected ideas for the CLI");
        };
        assert_eq!(
            ideas
                .iter()
                .map(|idea| idea.text.as_str())
                .collect::<Vec<_>>(),
            ["from parent", "from repo", "from src"]
        );
        assert_eq!(
            d.applicable_context(Some(cwd)).unwrap().unwrap(),
            format!("{HEADING}\n\n1. from parent\n2. from repo\n3. from src")
        );
        let mut bus = d.subscribe();
        assert!(matches!(
            d.handle(Request::CompleteIdea {
                cwd: cwd.into(),
                idea: "2".into()
            })
            .await,
            Response::Ok
        ));
        assert!(matches!(bus.try_recv(), Ok(BusMsg::IdeasChanged)));
        assert_eq!(
            d.applicable_context(Some(cwd)).unwrap().unwrap(),
            format!("{HEADING}\n\n1. from parent\n2. from src")
        );

        d.set_rule("", "global rule").unwrap();
        let context = d.applicable_context(Some(cwd)).unwrap().unwrap();
        assert!(context.ends_with(&format!(
            "global rule\n\n{HEADING}\n\n1. from parent\n2. from src"
        )));
        assert!(
            !d.applicable_context(None)
                .unwrap()
                .unwrap()
                .contains(HEADING)
        );
    }

    #[test]
    fn context_caps_the_number_of_ideas_and_cuts_at_character_boundaries() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let cwd = Path::new("/projects");
        let text = format!("{}extra", "ö".repeat(500));
        for time in (1..=31).rev() {
            d.save_idea(idea("/projects", &text, time)).unwrap();
        }
        let context = d.idea_context(cwd).unwrap().unwrap();
        let lines: Vec<_> = context.lines().skip(2).collect();
        assert_eq!(lines.len(), 30);
        assert_eq!(lines[0], format!("1. {}", "ö".repeat(500)));
        assert_eq!(lines[29], format!("30. {}", "ö".repeat(500)));
        assert!(d.complete_idea(cwd, "31").is_err());
    }

    #[test]
    fn save_validates_and_retries_upsert_by_id() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        assert!(d.save_idea(idea("relative", "text", 1)).is_err());
        assert!(d.save_idea(idea("/projects", " \n ", 1)).is_err());
        assert!(
            d.save_idea(idea("/projects", &"é".repeat(4001), 1))
                .is_err()
        );

        let mut bus = d.subscribe();
        let mut entry = idea("/projects", &"é".repeat(4000), 1);
        d.save_idea(entry.clone()).unwrap();
        assert!(matches!(bus.try_recv(), Ok(BusMsg::IdeasChanged)));
        d.save_idea(entry.clone()).unwrap();
        assert!(bus.try_recv().is_err());
        entry.text = "edited".into();
        d.save_idea(entry.clone()).unwrap();
        assert!(
            matches!(d.ideas_message().unwrap(), ServerMsg::Ideas { ideas } if ideas == [entry])
        );
    }
}
