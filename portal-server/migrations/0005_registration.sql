-- Self-registration (DESIGN §2.7, work items REG-01 … REG-03): what became of a request.
ALTER TABLE registration_requests ADD COLUMN user_id INTEGER REFERENCES users(id) ON DELETE SET NULL;
ALTER TABLE registration_requests ADD COLUMN reason TEXT;
CREATE INDEX registration_requests_team ON registration_requests (team_id, status);
