//! The contract suite on `PgLedger`, against an ephemeral database created on the server named by
//! `TEST_DATABASE_URL` (each check gets its own scratch database, dropped at the end). `#[ignore]`d:
//! `TEST_DATABASE_URL=postgres://user@host:port/postgres cargo test -p budget --test pg_suite -- --ignored`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::disallowed_methods,
    clippy::cast_possible_truncation,
    clippy::let_underscore_must_use,
    clippy::map_err_ignore,
    clippy::fn_params_excessive_bools,
    reason = "tests, examples and experiments assert and time by panicking and by the wall clock; they are not product code"
)]

use budget::contract::{self, pg_fixture};

fn url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL names a Postgres server this suite may create databases on")
}

macro_rules! checks {
    ($($name:ident => $id:literal,)*) => {
        $(
            #[tokio::test]
            #[ignore = "needs TEST_DATABASE_URL"]
            async fn $name() {
                let url = url();
                contract::run_one($id, || pg_fixture(&url)).await;
            }
        )*
    };
}

checks! {
    c01 => "C01",
    c02 => "C02",
    c03 => "C03",
    c04 => "C04",
    c05 => "C05",
    c06 => "C06",
    c07 => "C07",
    c08 => "C08",
    c09 => "C09",
    c10 => "C10",
    c12 => "C12",
    c13 => "C13",
    c14 => "C14",
    c15 => "C15",
    c16 => "C16",
    c17 => "C17",
    c18 => "C18",
    c19 => "C19",
    c20 => "C20",
    c21 => "C21",
    c22 => "C22",
    c23 => "C23",
    c24 => "C24",
    c25 => "C25",
    c26 => "C26",
    c27 => "C27",
    c28 => "C28",
    c29 => "C29",
    c30 => "C30",
    c31 => "C31",
    c32 => "C32",
    c33 => "C33",
    c34 => "C34",
    c35 => "C35",
    c36 => "C36",
    c37 => "C37",
    c38 => "C38",
    c39 => "C39",
    c41 => "C41",
    c42 => "C42",
    c43 => "C43",
    c44 => "C44",
    c45 => "C45",
    c46 => "C46",
    c47 => "C47",
    c48 => "C48",
    c49 => "C49",
    c50 => "C50",
    c51 => "C51",
    c52 => "C52",
    c53 => "C53",
    c55 => "C55",
    c56 => "C56",
    c57 => "C57",
    c58 => "C58",
    c59 => "C59",
    c60 => "C60",
    c61 => "C61",
    c62 => "C62",
    c63 => "C63",
    c65 => "C65",
    c66 => "C66",
    c67 => "C67",
    c68 => "C68",
    c69 => "C69",
    c70 => "C70",
    c71 => "C71",
    c72 => "C72",
    c73 => "C73",
    c74 => "C74",
    c75 => "C75",
    c76 => "C76",
    c77 => "C77",
    c78 => "C78",
    c79 => "C79",
    c80 => "C80",
    c81 => "C81",
    c82 => "C82",
    c83 => "C83",
    c84 => "C84",
    c85 => "C85",
    c86 => "C86",
    c87 => "C87",
    c88 => "C88",
    c89 => "C89",
    c90 => "C90",
    c91 => "C91",
    c92 => "C92",
    c93 => "C93",
    c94 => "C94",
    c95 => "C95",
    c96 => "C96",
    c97 => "C97",
    c98 => "C98",
    c99 => "C99",
    c100 => "C100",
    c101 => "C101",
    c102 => "C102",
    c103 => "C103",
    c104 => "C104",
    c105 => "C105",
    c106 => "C106",
    c107 => "C107",
    c108 => "C108",
    c109 => "C109",
    c110 => "C110",
    c111 => "C111",
    c112 => "C112",
    c113 => "C113",
}
