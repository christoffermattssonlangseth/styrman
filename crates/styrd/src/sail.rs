//! The sailing game's leaderboard (the game behind the boat over a chat): in team
//! mode each workspace keeps every person's best run. Outside team mode, outside
//! any workspace, or for someone who can't see the workspace there is no board and
//! nothing is kept: the phone keeps its own best.

use super::Daemon;
use crate::policy::{self, Person};
use anyhow::{Result, ensure};
use styr_core::event::now_ms;
use styr_core::ids::SessionId;
use styr_core::ipc::WorkspaceInfo;
use styr_core::phone::{SailEntry, ServerMsg};

/// Places on the board.
pub(crate) const BOARD_SIZE: usize = 10;
/// Further than any run gets (the game's top speed): a sanity bound, not a cap.
const MAX_MILES: f64 = 100_000.0;
const MAX_COINS: u32 = 1_000_000;

impl Daemon {
    /// The workspace whose board `person` sees from `session`: the workspace of
    /// the session's own folder, in team mode, when they're its member or the
    /// team's owner.
    fn sail_workspace(
        &self,
        session: &SessionId,
        person: Option<&Person>,
    ) -> Result<Option<WorkspaceInfo>> {
        let g = self.lock();
        if g.store.team_mode()? != policy::Mode::Team {
            return Ok(None);
        }
        let Some(person) = person else {
            return Ok(None);
        };
        ensure!(g.store.session(session)?.is_some(), "unknown session");
        let Some(folder) = g.store.session_folders(session)?.into_iter().next() else {
            return Ok(None);
        };
        let workspace = Self::folder_workspace(&g.store, &folder)?;
        Ok(workspace.filter(|w| {
            person.role == policy::Role::Owner || w.people.iter().any(|p| p.id == person.id)
        }))
    }

    pub(crate) fn sail_board(
        &self,
        session: &SessionId,
        person: Option<&Person>,
    ) -> Result<ServerMsg> {
        let workspace = self.sail_workspace(session, person)?;
        self.board_message(session, workspace.as_ref(), person)
    }

    /// Keep a finished run on the board of the session's workspace (viewers' too:
    /// it is a game, not work). Without a board it is not kept anywhere.
    pub(crate) fn post_sail_run(
        &self,
        session: &SessionId,
        person: Option<&Person>,
        miles: f64,
        coins: u32,
    ) -> Result<ServerMsg> {
        ensure!(
            miles.is_finite() && (0.0..=MAX_MILES).contains(&miles) && coins <= MAX_COINS,
            "that run doesn't look right"
        );
        let workspace = self.sail_workspace(session, person)?;
        if let (Some(w), Some(p)) = (&workspace, person) {
            self.lock()
                .store
                .add_sail_run(&w.id, &p.id, miles, coins, now_ms())?;
        }
        self.board_message(session, workspace.as_ref(), person)
    }

    fn board_message(
        &self,
        session: &SessionId,
        workspace: Option<&WorkspaceInfo>,
        person: Option<&Person>,
    ) -> Result<ServerMsg> {
        let Some(workspace) = workspace else {
            return Ok(ServerMsg::SailBoard {
                session: session.clone(),
                workspace: None,
                entries: Vec::new(),
                place: None,
            });
        };
        let me = person.map(|p| p.id.as_str());
        let board = self.lock().store.sail_board(&workspace.id)?;
        let place = board
            .iter()
            .position(|b| Some(b.person.as_str()) == me)
            .map(|i| i as u32 + 1);
        let entries = board
            .into_iter()
            .take(BOARD_SIZE)
            .enumerate()
            .map(|(i, b)| SailEntry {
                rank: i as u32 + 1,
                me: Some(b.person.as_str()) == me,
                person: b.person,
                name: b.name,
                miles: b.miles,
                coins: b.coins,
                at_ms: b.at_ms,
            })
            .collect();
        Ok(ServerMsg::SailBoard {
            session: session.clone(),
            workspace: Some(workspace.name.clone()),
            entries,
            place,
        })
    }
}
