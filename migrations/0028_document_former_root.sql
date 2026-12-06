-- Keep one former checkout root while legacy absolute document keys need it.
-- The current root is still recorded by every maintained project open.
ALTER TABLE projects ADD COLUMN former_document_root TEXT;
