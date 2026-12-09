use sepia_gateway::database::DatabaseKind;

#[test]
fn database_kind_selects_the_supported_sqlx_url_schemes() {
    assert_eq!(
        DatabaseKind::from_url("sqlite://./sepia.db").unwrap(),
        DatabaseKind::Sqlite
    );
    assert_eq!(
        DatabaseKind::from_url("postgres://localhost/sepia").unwrap(),
        DatabaseKind::Postgres
    );
    assert_eq!(
        DatabaseKind::from_url("postgresql://localhost/sepia").unwrap(),
        DatabaseKind::Postgres
    );
    assert_eq!(
        DatabaseKind::from_url("mysql://localhost/sepia").unwrap(),
        DatabaseKind::MySql
    );
}

#[test]
fn database_kind_rejects_unknown_or_missing_schemes() {
    assert!(DatabaseKind::from_url("redis://localhost/0").is_err());
    assert!(DatabaseKind::from_url("sepia.db").is_err());
}
