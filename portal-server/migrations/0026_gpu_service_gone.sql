-- 0025's "kept for a service" is gone: a service gets its GPUs as any project does, by an
-- allocation with no end (DESIGN §11.2) to the project that runs it.
ALTER TABLE gpus DROP COLUMN service;
