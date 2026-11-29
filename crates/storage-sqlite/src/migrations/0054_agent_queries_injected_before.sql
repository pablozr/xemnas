-- 1 when the decision the agent opened had been delivered by a context
-- injection in the 24 hours before the lookup; NULL for other tools and
-- outcomes. It is a proxy for the agent opening what it received.
ALTER TABLE agent_queries ADD COLUMN injected_before INTEGER;
