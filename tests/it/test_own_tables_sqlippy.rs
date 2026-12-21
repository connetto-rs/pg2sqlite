pub(crate) const AUDIT_TABLE: &str = "rls_violations";

pub(crate) const SOURCE: &str = "
CREATE ROLE app;
CREATE ROLE note_owner BYPASSRLS;
CREATE TABLE notes (
  id INT PRIMARY KEY,
  author TEXT NOT NULL,
  revision INT NOT NULL DEFAULT 0
);
CREATE TABLE note_log (note_id INT NOT NULL, revision INT NOT NULL);
GRANT SELECT, INSERT, UPDATE, DELETE ON notes TO app;
GRANT SELECT, INSERT ON note_log TO note_owner;
ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY notes_read ON notes FOR SELECT USING (author = current_user);
CREATE POLICY notes_write ON notes FOR ALL
  USING (author = current_user) WITH CHECK (author = current_user);
CREATE FUNCTION bump_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  NEW.revision := OLD.revision + 1;
  RETURN NEW;
END
$$;
CREATE TRIGGER notes_bump BEFORE UPDATE ON notes
  FOR EACH ROW EXECUTE FUNCTION bump_revision();
CREATE FUNCTION log_note() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN
  INSERT INTO public.note_log VALUES (NEW.id, NEW.revision);
  RETURN NULL;
END
$$;
ALTER FUNCTION log_note() OWNER TO note_owner;
CREATE TRIGGER notes_log AFTER UPDATE OF author ON notes
  FOR EACH ROW EXECUTE FUNCTION log_note();
CREATE FUNCTION check_note() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.revision < 0 THEN
    RAISE EXCEPTION 'negative revision';
  END IF;
  RETURN NULL;
END
$$;
CREATE CONSTRAINT TRIGGER notes_check AFTER INSERT ON notes
  DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_note();
CREATE TABLE note_bodies (
  note_id INT NOT NULL,
  locale TEXT NOT NULL,
  body TEXT NOT NULL,
  PRIMARY KEY (note_id, locale)
);
GRANT SELECT, INSERT, UPDATE, DELETE ON note_bodies TO app;
CREATE INDEX note_bodies_search ON note_bodies USING GIN (to_tsvector('english', body));
";
