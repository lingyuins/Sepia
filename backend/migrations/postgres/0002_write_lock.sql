CREATE TABLE sepia_write_lock (id BIGINT PRIMARY KEY CHECK (id = 1));
INSERT INTO sepia_write_lock (id) VALUES (1);
