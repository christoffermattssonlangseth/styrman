Real agy screens with a menu on them, one per `.txt` file, named
`agy-<version>-<what>.txt`. `every_text_fixture_reads` (crates/styr/src/pty.rs) runs
each through `detect_agy_prompt` and expects a menu with Yes and No options.
To add one from `styr agents`' unread-menu captures, see docs/guide.md
("When an agent update breaks a menu").
