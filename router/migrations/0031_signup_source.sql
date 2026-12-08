ALTER TABLE oidc_states ADD COLUMN signup_source JSONB;
ALTER TABLE users ADD COLUMN signup_source JSONB;
