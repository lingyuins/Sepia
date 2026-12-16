-- Conversation-sticky ordering replaces priority as the default: routes that
-- were on the plain saved order move to it once; any later explicit choice is
-- left alone.
UPDATE routes SET strategy = 'conversation-sticky' WHERE strategy = 'priority';
