-- A GPU kept for a service (DESIGN §11.1): it is in no node's access plan, so nobody's
-- container gets it, and it cannot be asked for. The text says what runs on it.
-- NULL: given out as the node's mode says.
ALTER TABLE gpus ADD COLUMN service TEXT;
