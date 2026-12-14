CREATE TABLE IF NOT EXISTS workspace (
  root TEXT PRIMARY KEY, secret BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS revision (
  generation INTEGER PRIMARY KEY, view TEXT UNIQUE NOT NULL, metadata TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS blob (
  hash TEXT PRIMARY KEY, source TEXT NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS file (
  rev INTEGER, id INTEGER, path TEXT, hash TEXT, metadata TEXT, unit TEXT,
  PRIMARY KEY(rev,id), UNIQUE(rev,path)
);
CREATE TABLE IF NOT EXISTS symbol (
  rev INTEGER, id INTEGER, semantic_key TEXT, file_id INTEGER, data TEXT,
  PRIMARY KEY(rev,id), UNIQUE(rev,semantic_key)
);
CREATE TABLE IF NOT EXISTS occurrence (
  rev INTEGER, site INTEGER, file_id INTEGER, start_byte INTEGER, end_byte INTEGER,
  role TEXT, symbol_id INTEGER, unresolved TEXT,
  PRIMARY KEY(rev,site)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS by_span ON occurrence(rev,file_id,start_byte,end_byte);
CREATE TABLE IF NOT EXISTS edge (
  rev INTEGER, src INTEGER, kind TEXT, dst INTEGER, site INTEGER, origin INTEGER, evidence TEXT, data TEXT,
  PRIMARY KEY(rev,src,kind,dst,site,origin)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS edge_in ON edge(rev,dst,kind,src,site,origin);
CREATE INDEX IF NOT EXISTS edge_owner ON edge(rev,origin);
CREATE TABLE IF NOT EXISTS endpoint (
  rev INTEGER, site INTEGER, data TEXT, PRIMARY KEY(rev,site)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS observation (
  rev INTEGER, target TEXT, site INTEGER, data TEXT, PRIMARY KEY(rev,target,site)
) WITHOUT ROWID;
CREATE VIRTUAL TABLE IF NOT EXISTS search USING fts5(name, signature, path, docs, tokens, tokenize='unicode61');
-- Normalized multiword identifiers, without a second copy of the source.
CREATE VIRTUAL TABLE IF NOT EXISTS compound USING fts5(terms, content='');
