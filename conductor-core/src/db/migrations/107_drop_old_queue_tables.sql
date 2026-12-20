-- The milestone queue as conductor kept it up to 0.34 (#4033). 0.35 moved it to runkon-queue's
-- tables (#4021) and kept these, unused. Their indexes go with them.
DROP TABLE IF EXISTS ticket_checks;
DROP TABLE IF EXISTS queue_runner;
DROP TABLE IF EXISTS queue_items;
