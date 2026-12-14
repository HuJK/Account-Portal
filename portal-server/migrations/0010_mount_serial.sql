-- Machines learn the mount points with the volume list, whose ETag is the team serial
-- (DESIGN §10.8): a change of the list has to move it.
CREATE TRIGGER mount_points_serial_i AFTER INSERT ON mount_points BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = NEW.team_id; END;
CREATE TRIGGER mount_points_serial_d AFTER DELETE ON mount_points BEGIN
  UPDATE teams SET serial = serial + 1 WHERE id = OLD.team_id; END;
