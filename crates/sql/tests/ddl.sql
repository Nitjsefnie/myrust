# Databases.
CREATE DATABASE a
CREATE DATABASE a
CREATE DATABASE IF NOT EXISTS a
CREATE DATABASE `b-ä c` CHARACTER SET latin1
CREATE DATABASE c COLLATE utf8mb4_bin ENCRYPTION='n'
CREATE DATABASE c2 CHARACTER SET utf8mb4 COLLATE latin1_bin
CREATE DATABASE `ends `
CREATE DATABASE ``
CREATE DATABASE mysql
CREATE DATABASE IF NOT EXISTS mysql
CREATE DATABASE aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
ALTER DATABASE a CHARACTER SET latin1
ALTER DATABASE CHARACTER SET latin1
ALTER DATABASE nowhere CHARACTER SET latin1
ALTER DATABASE mysql CHARACTER SET latin1
ALTER DATABASE a READ ONLY = 1
ALTER DATABASE a COLLATE utf8mb4_bin
DROP DATABASE a
ALTER DATABASE a READ ONLY = 1 COLLATE utf8mb4_bin
ALTER DATABASE a READ ONLY = 0 COLLATE utf8mb4_bin
USE nowhere
USE a
USE INFORMATION_SCHEMA
USE a
ALTER DATABASE ENCRYPTION = 'Y'
DROP DATABASE nowhere
DROP DATABASE IF EXISTS nowhere
DROP DATABASE mysql
DROP DATABASE a
DROP DATABASE `b-ä c`
DROP DATABASE c
DROP TABLE t
DROP TABLE IF EXISTS nowhere.t, nowhere.u
DROP TABLE nowhere.t, nowhere.u
DROP TABLE nowhere.t, nowhere.t
DROP TEMPORARY TABLE IF EXISTS nowhere.t
DROP TEMPORARY TABLE nowhere.t
# CREATE TABLE.
CREATE TABLE t (a INT)
CREATE TABLE nowhere.t (a INT)
CREATE DATABASE d
USE d
CREATE TABLE ints (a TINYINT, b SMALLINT UNSIGNED NOT NULL, c MEDIUMINT ZEROFILL, d INT(5) UNSIGNED ZEROFILL, e BIGINT NOT NULL DEFAULT -5, f BOOL DEFAULT TRUE, g INT DEFAULT 0x10, h BIT(9) DEFAULT b'101', i BIT)
sdi d ints
CREATE TABLE decimals (a DECIMAL, b DECIMAL(10,3) DEFAULT 1.5, c DECIMAL(5) UNSIGNED DEFAULT '7', d FLOAT DEFAULT 1.25, e DOUBLE(8,2), f FLOAT(30), g DECIMAL(65,30))
sdi d decimals
CREATE TABLE texts (a CHAR, b CHAR(10) DEFAULT 'x', c VARCHAR(100) NOT NULL DEFAULT '' COMMENT 'it''s', d TEXT, e TINYTEXT, f TEXT(300), g VARCHAR(20) CHARACTER SET latin1, h VARCHAR(20) COLLATE utf8mb4_bin, i BINARY(4) DEFAULT 'ab', j VARBINARY(9) DEFAULT 0x4142, k BLOB, l CHAR(3) BINARY, m VARCHAR(5) CHARACTER SET latin1 COLLATE latin1_german1_ci DEFAULT 'ä')
sdi d texts
CREATE TABLE enums (a ENUM('x','y ','z') NOT NULL, b ENUM('a','b') DEFAULT 'B', c SET('p','q','r') DEFAULT 'r,p', d SET('one') CHARACTER SET latin1)
sdi d enums
CREATE TABLE times (a DATE, b DATETIME(3) DEFAULT CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3), c TIMESTAMP NULL, d TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, e TIME(6) DEFAULT '10:11:12.5', f YEAR DEFAULT 2001, g DATE DEFAULT '2020-02-29', h DATETIME DEFAULT '2020-01-01 10:00:00', i TIMESTAMP DEFAULT '2020-01-01 10:00:00')
sdi d times
CREATE TABLE others (a JSON, b GEOMETRY NOT NULL SRID 0, c POINT, d VECTOR(3), e SERIAL)
sdi d others
CREATE TABLE ks (a INT NOT NULL, b VARCHAR(50), c TEXT, d INT UNIQUE COMMENT 'u', PRIMARY KEY (a), KEY (b), KEY b (b, a), KEY n (c(10)), UNIQUE KEY (b(5), d DESC), KEY (d) USING HASH, KEY (a) USING BTREE COMMENT 'x' INVISIBLE)
CREATE TABLE ks (a INT NOT NULL, b VARCHAR(50), c TEXT, d INT UNIQUE COMMENT 'u', PRIMARY KEY (a), KEY (b), KEY n (c(10)), UNIQUE KEY (b(5), d DESC), KEY (d) USING HASH, KEY (a) USING BTREE COMMENT 'x' INVISIBLE, FULLTEXT (c), FULLTEXT f2 (b, c) WITH PARSER ngram)
sdi d ks
CREATE TABLE ks2 (a INT, b INT, UNIQUE (a), UNIQUE (b), KEY (a), KEY a_2 (b), KEY (a, b), KEY (a))
sdi d ks2
CREATE TABLE ks3 (g POINT NOT NULL SRID 0, h GEOMETRY NOT NULL, SPATIAL KEY (g), SPATIAL (h))
sdi d ks3
CREATE TABLE ks4 (a INT NOT NULL UNIQUE, b INT NOT NULL AUTO_INCREMENT, PRIMARY KEY (b, a)) AUTO_INCREMENT = 5
sdi d ks4
CREATE TABLE opts (a INT) COMMENT='c' ROW_FORMAT=COMPRESSED KEY_BLOCK_SIZE=4 CHARSET=latin1 MAX_ROWS=10 MIN_ROWS=2 AVG_ROW_LENGTH=100 CHECKSUM=1 DELAY_KEY_WRITE=1 PACK_KEYS=0 STATS_PERSISTENT=1 STATS_AUTO_RECALC=0 STATS_SAMPLE_PAGES=7
sdi d opts
CREATE TABLE opts2 (a VARCHAR(10), b CHAR(3) CHARACTER SET utf8mb4) COLLATE latin1_bin ROW_FORMAT=REDUNDANT
sdi d opts2
CREATE TABLE gen (a INT, b INT AS (a + 1), c INT GENERATED ALWAYS AS (a * 2) STORED NOT NULL, d INT DEFAULT (1 + 2), e VARCHAR(10) DEFAULT ('x'), KEY (b), CHECK (a > 0), CONSTRAINT nn CHECK (a < b OR a IS NULL) NOT ENFORCED, f INT CHECK (f <> 3))
sdi d gen
CREATE TABLE func (a INT, b VARCHAR(20), KEY ((a + 1)), KEY fx ((a * 2) DESC, b), UNIQUE KEY ((coalesce(b, 'x'))))
sdi d func
CREATE TABLE inv (a INT, b INT INVISIBLE, c INT NOT NULL INVISIBLE DEFAULT 4)
sdi d inv
CREATE TABLE p (id INT PRIMARY KEY, u INT UNIQUE, v INT, s VARCHAR(20), KEY (v))
CREATE TABLE ch (a INT, b INT, c INT REFERENCES p (id), CONSTRAINT fk1 FOREIGN KEY (a) REFERENCES p (id) ON DELETE CASCADE ON UPDATE SET NULL, FOREIGN KEY ix (b) REFERENCES p (u), FOREIGN KEY (a, b) REFERENCES q (x, y))
SET foreign_key_checks = 0
CREATE TABLE ch (a INT, b INT, c INT REFERENCES p (id), CONSTRAINT fk1 FOREIGN KEY (a) REFERENCES p (id) ON DELETE CASCADE ON UPDATE SET NULL, FOREIGN KEY ix (b) REFERENCES p (u), FOREIGN KEY (a, b) REFERENCES q (x, y))
sdi d ch
CREATE TABLE q (x INT, y INT, UNIQUE (x, y))
sdi d ch
SET foreign_key_checks = 1
CREATE TABLE selfref (id INT PRIMARY KEY, up INT, FOREIGN KEY (up) REFERENCES selfref (id))
sdi d selfref
CREATE TABLE bad (a INT, FOREIGN KEY (a) REFERENCES p (v))
CREATE TABLE bad (a BIGINT, FOREIGN KEY (a) REFERENCES p (id))
CREATE TABLE bad (a INT, FOREIGN KEY (a) REFERENCES p (w))
CREATE TABLE bad (a INT, FOREIGN KEY (b) REFERENCES p (id))
CREATE TABLE bad (a INT, FOREIGN KEY (a) REFERENCES p (id, u))
CREATE TABLE bad (a INT NOT NULL, FOREIGN KEY (a) REFERENCES p (id) ON DELETE SET NULL)
CREATE TABLE bad (a INT, CONSTRAINT fk1 FOREIGN KEY (a) REFERENCES p (id))
DROP TABLE p
TRUNCATE TABLE p
# What is refused.
CREATE TABLE ints (a INT)
CREATE TABLE IF NOT EXISTS ints (a INT)
CREATE TABLE bad (a INT, A INT)
CREATE TABLE bad (`a ` INT)
CREATE TABLE bad (a INT DEFAULT 'x')
CREATE TABLE bad (a TINYINT DEFAULT 300)
CREATE TABLE bad (a INT NOT NULL DEFAULT NULL)
CREATE TABLE bad (a DATE DEFAULT '2020-02-30')
CREATE TABLE bad (a TEXT DEFAULT 'x')
CREATE TABLE bad (a DATETIME(2) DEFAULT CURRENT_TIMESTAMP)
CREATE TABLE bad (a INT ON UPDATE CURRENT_TIMESTAMP)
CREATE TABLE bad (a VARCHAR(70000))
CREATE TABLE bad (a VARCHAR(20000))
CREATE TABLE bad (a CHAR(300))
CREATE TABLE bad (a VARCHAR(16000), b VARCHAR(16000))
CREATE TABLE bad (a DECIMAL(5,7))
CREATE TABLE bad (a DECIMAL(66,1))
CREATE TABLE bad (a FLOAT(5,6))
CREATE TABLE bad (a BIT(65))
CREATE TABLE bad (a ENUM('a','a'))
CREATE TABLE bad (a ENUM('a') DEFAULT 'b')
CREATE TABLE bad (a SET('a','b,c'))
CREATE TABLE bad (a INT AUTO_INCREMENT)
CREATE TABLE bad (a INT AUTO_INCREMENT, b INT AUTO_INCREMENT, KEY (a), KEY (b))
CREATE TABLE bad (a INT AUTO_INCREMENT, b INT, KEY (b, a))
CREATE TABLE bad (a INT AUTO_INCREMENT DEFAULT 1 PRIMARY KEY)
CREATE TABLE bad (a TEXT, KEY (a))
CREATE TABLE bad (a INT, KEY (a(3)))
CREATE TABLE bad (a INT, KEY (b))
CREATE TABLE bad (a INT, KEY (a, a))
CREATE TABLE bad (a INT, KEY k (a), KEY K (a))
CREATE TABLE bad (a INT, KEY `PRIMARY` (a))
CREATE TABLE bad (a INT NULL, PRIMARY KEY (a))
CREATE TABLE bad (a INT PRIMARY KEY, b INT PRIMARY KEY)
CREATE TABLE bad (a JSON, KEY (a))
CREATE TABLE bad (a VARCHAR(1000), KEY (a))
CREATE TABLE bad (a VARCHAR(1000), UNIQUE KEY (a))
CREATE TABLE bad (a VARCHAR(500), b VARCHAR(500), KEY (a, b))
CREATE TABLE bad (a INT INVISIBLE)
CREATE TABLE bad (a INT NOT NULL UNIQUE INVISIBLE, b INT, KEY (b) INVISIBLE)
CREATE TABLE bad (a INT, b INT, UNIQUE KEY (b) INVISIBLE, PRIMARY KEY (a) INVISIBLE)
CREATE TABLE bad (a INT AS (b))
CREATE TABLE bad (a INT AS (c), b INT, c INT AS (b))
CREATE TABLE bad (a INT AS (rand()))
CREATE TABLE bad (a INT AS (b), b INT AUTO_INCREMENT PRIMARY KEY)
CREATE TABLE bad (a INT, CHECK (b > 1))
CREATE TABLE bad (a INT CHECK (b > 1), b INT)
CREATE TABLE bad (a INT, CHECK (a + 1))
CREATE TABLE bad (a INT, CONSTRAINT nn CHECK (a > 1))
CREATE TABLE bad (a INT, KEY ((b + 1)))
CREATE TABLE bad (a INT, KEY ((a)))
CREATE TABLE bad (a INT, PRIMARY KEY ((a + 1)))
CREATE TABLE bad (a INT) ENGINE = nonsense
CREATE TABLE bad (a INT) CHARSET latin1 COLLATE utf8mb4_bin
CREATE TABLE bad (a GEOMETRY, SPATIAL KEY (a))
CREATE TABLE bad (a INT, SPATIAL KEY (a))
CREATE TABLE bad (a INT, FULLTEXT KEY (a))
CREATE TABLE bad ()
CREATE TABLE bad (KEY (a))
CREATE TABLE aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (a INT)
CREATE TABLE bad (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa INT)
SET sql_mode = ''
CREATE TABLE loose (a VARCHAR(70000), b ENUM('a','a'), c TEXT DEFAULT '', d INT DEFAULT 5) ENGINE = nonsense
sdi d loose
CREATE TABLE loose2 (a VARCHAR(1000), KEY (a), t TIMESTAMP NOT NULL)
sdi d loose2
SET sql_mode = DEFAULT
SET sql_generate_invisible_primary_key = 1
CREATE TABLE gipk (a INT)
sdi d gipk
SET sql_generate_invisible_primary_key = 0
SET explicit_defaults_for_timestamp = 0
CREATE TABLE ts (a TIMESTAMP, b TIMESTAMP DEFAULT '2020-01-01 00:00:00')
sdi d ts
SET explicit_defaults_for_timestamp = 1
# LIKE, RENAME, TRUNCATE, DROP.
CREATE TABLE ks_like LIKE ks
sdi d ks_like
CREATE TABLE gen_like LIKE gen
sdi d gen_like
CREATE TABLE ch_like LIKE ch
sdi d ch_like
CREATE TABLE ks_like LIKE ks
CREATE TABLE IF NOT EXISTS ks_like LIKE ks
CREATE TABLE bad LIKE nothing
CREATE TABLE bad LIKE nowhere.nothing
RENAME TABLE selfref TO selfref2, gen TO gen2
sdi d selfref2
sdi d gen2
SET foreign_key_checks = 0
RENAME TABLE p TO parent2
sdi d ch
RENAME TABLE ch TO ch2
sdi d ch2
SET foreign_key_checks = 1
RENAME TABLE nothing TO x
RENAME TABLE ints TO enums
RENAME TABLE ints TO nowhere.ints
RENAME TABLE ints TO x, x TO ints
RENAME TABLE ints TO x, nothing TO y
TRUNCATE TABLE ints
sdi d ints
TRUNCATE TABLE nothing
TRUNCATE TABLE selfref2
DROP TABLE ints, nothing
DROP TABLE ints
DROP TABLE IF EXISTS ints, enums
DROP TABLE parent2, ch2
DROP TABLE parent2, ch2, q
DROP DATABASE d
# ALTER TABLE, CREATE INDEX, DROP INDEX.
CREATE DATABASE e
USE e
CREATE TABLE t (a INT, b VARCHAR(20) DEFAULT 'x', c INT NOT NULL, KEY (b), KEY k (a, c), CHECK (c > 0))
ALTER TABLE t ADD COLUMN d INT DEFAULT 5, ADD COLUMN e INT FIRST, ADD f DATE AFTER a
sdi e t
ALTER TABLE t DROP COLUMN e, DROP COLUMN b
sdi e t
ALTER TABLE t MODIFY a BIGINT NOT NULL, CHANGE d dd VARCHAR(5) AFTER c
sdi e t
ALTER TABLE t ADD PRIMARY KEY (a), ADD UNIQUE (f), DROP KEY k, ADD CONSTRAINT nn CHECK (a <> 3)
sdi e t
ALTER TABLE t ALTER c SET DEFAULT 9, ALTER dd DROP DEFAULT, RENAME COLUMN f TO ff, RENAME KEY f TO fkey
sdi e t
ALTER TABLE t COMMENT = 'new', CHARSET = latin1
sdi e t
ALTER TABLE t CONVERT TO CHARACTER SET utf8mb4
sdi e t
CREATE INDEX i1 ON t (dd, c)
CREATE UNIQUE INDEX i1 ON t (dd)
DROP INDEX i1 ON t
DROP INDEX i1 ON t
DROP INDEX `PRIMARY` ON t
sdi e t
ALTER TABLE t DROP CHECK nn, ALTER CHECK t_chk_1 NOT ENFORCED
sdi e t
ALTER TABLE t DROP CONSTRAINT t_chk_1
ALTER TABLE t DROP CONSTRAINT t_chk_1
ALTER TABLE t RENAME TO t2
ALTER TABLE t2 RENAME TO t, ADD g INT
sdi e t
ALTER TABLE t DROP COLUMN nothing
ALTER TABLE t DROP KEY nothing
ALTER TABLE t DROP FOREIGN KEY nothing
ALTER TABLE t MODIFY nothing INT
ALTER TABLE t ADD a INT
ALTER TABLE t ADD z INT AFTER nothing
ALTER TABLE t RENAME KEY nothing TO x
ALTER TABLE t ALTER nothing SET DEFAULT 1
ALTER TABLE nothing ADD a INT
ALTER TABLE t DROP a, DROP ff, DROP c, DROP dd, DROP g
CREATE TABLE p (id INT PRIMARY KEY, u INT)
ALTER TABLE t ADD r INT, ADD FOREIGN KEY (r) REFERENCES p (id)
sdi e t
ALTER TABLE t DROP COLUMN r
ALTER TABLE t DROP FOREIGN KEY t_ibfk_1
sdi e t
DROP DATABASE e
CREATE DATABASE w
USE w
create table t1 (a int not null, b varchar(20) default 'x', c decimal(10,2), d datetime(3), key(b))
create view v1 as select a, b from t1
create or replace view v1 as select a+1, concat(b,'x'), c*2, d, now(), 1.5, 'abc', a from t1
create view v2 (x,y) as select a, b from t1 where a > 1 order by b
create view v2 as select 1
create view if not exists v2 as select 1
alter view v2 as select a from t1 with check option
create view v3 as select * from v2 join t1 using (a)
create view v4 as select count(*) c, max(a), min(d), avg(c), sum(c), group_concat(b) from t1 group by b
create algorithm=merge view v5 as select count(*) from t1
create view v6 as select a from t1 union select 5
create view v7 as select * from (select a from t1) x
create view v8 as select a from t1 where a in (select a from v1) and exists (select 1) limit 3
create view v9 as select @a
create view v9 as select a, a from t1
create view v9 as select a from t1 into @x
create view v9 as select 1, 1, 'x' as `1`
create view v9 as select a as x, b as x from t1
create view v9 (a,b,c) as select 1
create view v9 (a,a) as select 1,2
create view v9 as select a from nosuch
create view v9 as select nosuch from t1
create view nodb.v9 as select 1
create view v9 as select * from v9
create or replace view v1 as select * from v1
create or replace view t1 as select 1
alter view t1 as select 1
alter view nosuch as select 1
create view v10 as select count(*) from t1 with check option
drop view v1, nosuch
drop view t1
drop view if exists nosuch, t1
drop table t1
create table t1 (a int)
drop view v2
rename table v7 to v77
drop view v3, v4
create view v3 as with q as (select a from t1), r(z) as (select 2) select * from q, r, q as q2
create view v11 as select a from t1 as `x y` left join (select 1 as z) y on y.z = `x y`.a where not (a = 3 or a is null) group by a having a > 1 order by a desc
DROP DATABASE w
# partitions
create database parted
use parted
create table r (a int not null, b int, key(b)) partition by range(a) (partition p0 values less than (10), partition p1 values less than (20))
create table no1 (a int) partition by range(a) (partition p0 values less than (10), partition p1 values less than (5))
create table no2 (a int, b int primary key) partition by hash(a)
create table no3 (a varchar(5)) partition by hash(a)
create table no4 (a int) partition by range(a)
create table no5 (a int) partition by list(a) (partition p0 values in (1), partition p1 values in (1))
create table no6 (a int) partition by hash(rand())
create table no7 (a int) partition by hash(1)
create table no8 (a int) partition by range(a) (partition p0 values less than (1), partition P0 values less than (2))
create table no9 (a int unsigned) partition by range(a) (partition p values less than (-1))
create table no10 (a int) partition by range columns(a) (partition p values less than ('a'))
create table no11 (a timestamp) partition by range(year(a)) (partition p values less than (1))
create temporary table no12 (a int) partition by hash(a)
create table l (a int, b varchar(10)) partition by list columns(a,b) subpartition by key(a) subpartitions 2 (partition p0 values in ((1,'a'),(null,'b')))
alter table r add partition (partition p1 values less than (30))
alter table r add partition partitions 2
alter table r drop partition p0, p1
alter table r drop partition nope
alter table r reorganize partition p0 into (partition p0 values less than (11))
alter table r coalesce partition 1
drop database parted
