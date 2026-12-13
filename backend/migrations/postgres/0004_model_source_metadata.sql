CREATE TABLE model_source_metadata (
    model TEXT NOT NULL,
    source TEXT NOT NULL,
    metadata TEXT NOT NULL,
    PRIMARY KEY (model, source)
);
