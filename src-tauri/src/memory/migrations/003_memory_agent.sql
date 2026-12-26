-- The agent that may read this namespace's logs in the background to extract facts.
-- NULL: none, so nothing is sent.
ALTER TABLE namespaces ADD COLUMN memory_agent TEXT;
