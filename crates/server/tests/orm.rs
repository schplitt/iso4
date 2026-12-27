//! Drizzle and Kysely on `env.db`. Their code and the two small adapters are in
//! `tests/orm`, whose `test:run` bundles them and starts this.

#![expect(clippy::unwrap_used, reason = "test helpers")]

mod common;
#[path = "common/database.rs"]
mod database;

use database::{json_in, Sandbox, Storage, Times};

#[test]
#[ignore = "started by the tests"]
fn storage_program() {
    database::storage_program();
}

#[test]
#[ignore = "needs the bundles of tests/orm"]
fn query_builders_work_on_env_db() {
    let storage = Storage::start();
    let ids = [storage.create(), storage.create()];
    let sandbox = Sandbox::start(None);
    sandbox.attach(&storage, &ids);
    let mut host = sandbox.connect();
    let bundles = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/orm/dist");
    // Some saves one after the other, on any disk.
    let limit = Times {
        wall: Some(55_000),
        ..Times::default()
    };
    let mut run = |name: &str, id| {
        let code = std::fs::read_to_string(format!("{bundles}/{name}/{name}.js")).unwrap();
        assert_eq!(host.prepare(name, &code, Some(id)), "");
        let run = host.start_prefix(name, limit);
        json_in(&host.finish(run))
    };
    assert_eq!(
        run("drizzle", ids[0]),
        concat!(
            r#"{"inserted":[{"id":1,"name":"ada","score":1.5,"active":true,"tags":["a","b"]},"#,
            r#"{"id":2,"name":"bob","score":null,"active":false,"tags":null}],"#,
            r#""updated":[{"score":2.5}],"#,
            r#""one":{"id":2,"name":"bob","score":null,"active":false,"tags":null},"none":true,"#,
            r#""joined":[{"name":"ada","title":"first"}],"added":[{"id":3}],"#,
            r#""all":[{"name":"ada","active":true},{"name":"bob","active":true},"#,
            r#"{"name":"cyd","active":true}],"failed":"failed","#,
            r#""names":[{"name":"ada"},{"name":"bob"},{"name":"cyd"}]}"#
        )
    );
    assert_eq!(
        run("kysely", ids[1]),
        concat!(
            r#"{"inserted":[{"id":1,"name":"ada","score":1.5},{"id":2,"name":"bob","score":null}],"#,
            r#""post":1,"updated":1,"one":{"id":1,"name":"ada","score":2.5},"none":true,"#,
            r#""joined":[{"name":"ada","title":"first"}],"added":[{"id":3}],"changed":1,"#,
            r#""all":[{"name":"ada"},{"name":"bob"},{"name":"cyd"}],"failed":1,"#,
            r#""transaction":"ERR_DB_TRANSACTION_UNSUPPORTED","#,
            r#""names":[{"name":"ada"},{"name":"bob"},{"name":"cyd"}]}"#
        )
    );
}
