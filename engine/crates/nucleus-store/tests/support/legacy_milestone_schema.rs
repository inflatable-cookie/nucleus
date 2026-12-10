// Tests that start with a fresh store and exercise an older upgrade have to
// restore the empty milestone tables their declared schema actually had.
fn restore_legacy_milestone_tables(db: &rusqlite::Connection) {
    db.execute_batch("DROP TABLE milestone_lanes; DROP TABLE milestones;")
        .unwrap();
    db.execute_batch(
        &include_str!("../../src/schema_v31_milestones.sql")
            .replace("milestones_v31", "milestones"),
    )
    .unwrap();
    db.execute_batch(include_str!("../../src/schema_v23_milestones.sql"))
        .unwrap();
}
