CREATE SCHEMA billing;

CREATE TYPE note_kind AS ENUM ('public', 'private');

CREATE DOMAIN short_text AS varchar(80);

CREATE SEQUENCE ticket_no;

CREATE TABLE note (
  id bigserial PRIMARY KEY,
  owner text NOT NULL,
  kind note_kind NOT NULL DEFAULT 'private',
  body short_text,
  secret text
);

ALTER TABLE note ENABLE ROW LEVEL SECURITY;
ALTER TABLE note FORCE ROW LEVEL SECURITY;

CREATE POLICY note_owner ON note TO rz_user
  USING (owner = current_setting('app.user', true))
  WITH CHECK (owner = current_setting('app.user', true));

CREATE POLICY "Admins read all" ON note FOR SELECT TO rz_admin USING (true);

CREATE POLICY no_empty ON note AS RESTRICTIVE FOR INSERT TO rz_user WITH CHECK (body <> '');

CREATE TABLE billing.invoice (
  id int PRIMARY KEY,
  total int NOT NULL
);

CREATE VIEW note_list AS SELECT id, owner, body FROM note;

CREATE MATERIALIZED VIEW note_count AS SELECT owner, count(*) AS n FROM note GROUP BY owner;

CREATE FUNCTION note_total() RETURNS bigint
  LANGUAGE sql STABLE
  BEGIN ATOMIC
    SELECT count(*) FROM note;
  END;

GRANT SELECT, INSERT ON TABLE note TO rz_user;
GRANT SELECT (id, owner, body), UPDATE (body) ON note TO rz_admin;
GRANT USAGE ON SEQUENCE note_id_seq TO rz_user;
GRANT SELECT ON note_list TO rz_user WITH GRANT OPTION;
GRANT SELECT (owner) ON note_count TO rz_user;
GRANT USAGE ON SEQUENCE ticket_no TO rz_user;
REVOKE USAGE ON TYPE note_kind FROM PUBLIC;
GRANT USAGE ON TYPE note_kind TO rz_user;
GRANT USAGE ON DOMAIN short_text TO rz_admin;
GRANT USAGE ON SCHEMA billing TO rz_user;
GRANT SELECT ON billing.invoice TO rz_user;
