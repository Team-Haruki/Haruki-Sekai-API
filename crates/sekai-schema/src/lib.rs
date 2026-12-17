//! The master schema conventions shared by the schema generator
//! (`tools/schemagen`, which writes `schema_info.json`, the Ent schemas and
//! the PostgreSQL DDL) and the ingest (`ingest_engine::MasterSchema`, which
//! reads `schema_info.json` and maps master files onto its tables). One
//! implementation, so the table a model is generated as and the table its
//! master file is written to cannot drift apart. See `docs/schema.md`.

pub mod naming;
