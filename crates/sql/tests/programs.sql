delimiter $$
drop database if exists programs$$
create database programs$$
use programs$$
create procedure p1() begin select 1 as a; select 'x', 2; end$$
call p1()$$
call p1()$$
create procedure p2(in a int, out b int, inout c varchar(20)) begin declare x int default 5; declare y, z int; set b = a + x; set c = concat(c, '-', b); set y = 7, z = y * 2, @z = z; select a, b, c, x, y, z; end$$
set @c = 'abc'$$
call p2(3, @b, @c)$$
select @b, @c, @z$$
call p2(4, @b, @c)$$
select @b, @c$$
call p2(4, 5, @c)$$
call p2(4)$$
call nosuch()$$
create procedure p1() select 1$$
create procedure if not exists p1() select 1$$
show warnings$$
create procedure p3(n int) begin declare i int default 0; declare s int default 0; w: while i < n do set i = i + 1; if i = 3 then iterate w; elseif i > 8 then leave w; else set s = s + i; end if; end while; select i, s; repeat set i = i - 1; until i < 3 end repeat; select i; l: loop set i = i + 1; if i > 6 then leave l; end if; end loop l; select i; end$$
call p3(5)$$
call p3(20)$$
create procedure p4(x int) begin case x when 1 then select 'one'; when 2 then select 'two'; else select 'many'; end case; case when x > 1 then select 'gt'; when x = 1 then select 'eq'; end case; end$$
call p4(1)$$
call p4(2)$$
call p4(0)$$
create procedure p5() begin declare continue handler for sqlexception select 'caught'; declare continue handler for 1051 begin get diagnostics condition 1 @m = message_text, @e = mysql_errno, @s = returned_sqlstate; select @m, @e, @s; end; drop table nosuch; select * from nosuch2; select 'after'; end$$
call p5()$$
create procedure p6() begin declare exit handler for not found select 'nf'; declare x int; select 1 into x from dual where 1 = 0; select 'not reached'; end$$
create procedure p6() begin declare x int; declare exit handler for not found select 'nf'; select 5 into x; select x; select 1 into x from dual where 1 = 0; select 'not reached'; end$$
call p6()$$
create procedure p7() begin declare a, b int; declare done int default 0; declare c cursor for select 1, 2 union all select 3, 4; declare continue handler for not found set done = 1; open c; r: loop fetch c into a, b; if done then leave r; end if; select a, b; end loop; close c; end$$
call p7()$$
call p7()$$
create procedure p8() begin signal sqlstate '45000' set message_text = 'my error', mysql_errno = 1234; end$$
call p8()$$
show warnings$$
create procedure p9() begin declare exit handler for sqlexception begin resignal set message_text = 'again'; end; call p8(); end$$
call p9()$$
show warnings$$
create procedure p10() begin declare continue handler for sqlwarning select 'w'; signal sqlstate '01234' set message_text = 'a warning'; select 'end'; end$$
call p10()$$
create function f1(a int) returns int deterministic return a * 2$$
select f1(3), f1(f1(4))$$
create function f2(s varchar(10)) returns varchar(30) begin declare r varchar(30); set r = concat(s, '!', f1(5)); return r; end$$
select f2('hey')$$
create function f3() returns int begin set @x = 1; end$$
create function f4() returns int begin if 1 = 0 then return 1; end if; end$$
select f4()$$
select f5()$$
create procedure pr(n int) begin if n > 0 then call pr(n - 1); end if; select n; end$$
call pr(2)$$
set max_sp_recursion_depth = 10$$
call pr(2)$$
show create procedure p2$$
show create function f2$$
drop procedure p1$$
drop procedure p1$$
drop procedure if exists p1$$
show warnings$$
call p1()$$
create procedure bad() select nosuchfunction(1), concat()$$
create procedure bad() begin declare x int; declare x int; end$$
create procedure bad() begin leave foo; end$$
create procedure bad() begin set nosuch = 1; end$$
create procedure bad() select 1 from$$
create procedure bad(a int, a int) select 1$$
create procedure bad() return 1$$
signal sqlstate '01000'$$
resignal$$
get diagnostics @n = number$$
select @n$$
drop database programs$$
create database programs$$
use programs$$
create table t (a int not null, b varchar(20) default 'd', c int) engine=memory$$
create table log (id int auto_increment, what varchar(50), key(id)) engine=memory$$
create trigger bi before insert on t for each row begin set new.c = new.a * 2; if new.b is null then set new.b = 'null!'; end if; end$$
create trigger ai after insert on t for each row insert into log(what) values (concat('ins ', new.a, new.b, new.c))$$
insert into t(a) values (1), (2)$$
insert into t(a, b) values (3, null)$$
select * from t$$
select * from log$$
create trigger ai after insert on t for each row set @x = 1$$
create trigger bi2 before insert on t for each row follows nosuch set @x = 1$$
create trigger bi2 before insert on t for each row precedes bi set new.a = new.a + 100$$
insert into t(a) values (5)$$
select * from t$$
create trigger bad before insert on t for each row set new.zz = 1$$
create trigger bad before insert on t for each row set @a = new.zz$$
create trigger bad before insert on t for each row set @a = old.a$$
create trigger bad after insert on t for each row set new.a = 1$$
create trigger bad before insert on t for each row select 1$$
create trigger bad before insert on nosuch for each row set @a = 1$$
create trigger bad before insert on t for each row commit$$
show create trigger bi$$
drop trigger bi2$$
insert into t(a) values (6)$$
drop trigger nosuch$$
drop trigger if exists nosuch$$
show warnings$$
create trigger rec after insert on log for each row insert into log(what) values ('x')$$
insert into log(what) values ('y')$$
drop trigger rec$$
create function cnt() returns int reads sql data begin declare n int; select count(*) into n from t; return n; end$$
select cnt()$$
select a, cnt() from t order by a$$
insert into t(a) values (cnt())$$
select * from t$$
create function ins(x int) returns int deterministic begin insert into log(what) values (concat('f', x)); return x; end$$
select ins(4)$$
select ins(a) from t order by a$$
select * from log$$
create function insl() returns int deterministic begin insert into log(what) values ('bad'); return 1; end$$
select insl() from log$$
create procedure cur() begin declare v int; declare w varchar(20); declare done int default 0; declare c cursor for select a, b from t order by a; declare continue handler for not found set done = 1; open c; repeat fetch c into v, w; if not done then select v, w; end if; until done end repeat; close c; end$$
call cur()$$
call cur()$$
create procedure dml(n int) begin declare i int default 0; while i < n do insert into t(a, b) values (i + 1000, 'loop'); set i = i + 1; end while; select count(*), max(a) from t; end$$
call dml(5)$$
call dml(3)$$
create procedure ddl() begin create table x (a int) engine=memory; insert into x values (1), (2); select * from x; drop table x; end$$
call ddl()$$
call ddl()$$
create procedure sub(n int) begin select a from t where a > (select min(a) from t) and a < n order by a; if exists (select 1 from t where a = n) then select 'yes'; else select 'no'; end if; end$$
call sub(6)$$
call sub(1000)$$
create procedure lim(n int) begin select a from t order by a limit n; end$$
call lim(2)$$
call lim(3)$$
create procedure pinto(out x int, out y varchar(20)) select a, b into x, y from t where a = 1$$
call pinto(@p, @q)$$
select @p, @q$$
select a into @r from t$$
select a, b into @r from t where a = 1$$
select a into @r from t where a = -1$$
show warnings$$
drop database programs$$
drop database if exists programs$$
create database programs$$
use programs$$
create table t (a int not null primary key, b varchar(20), c int) engine=memory$$
create table u (a int, d int) engine=memory$$
create table log (id int auto_increment, what varchar(80), key(id)) engine=memory$$
insert into t values (1,'one',1),(2,'two',2),(3,'three',3)$$
insert into u values (1,10),(2,20)$$
create trigger bu before update on t for each row begin set new.c = old.c + 1; insert into log(what) values (concat('bu ', old.a, old.b, '>', new.a, new.b)); end$$
create trigger au after update on t for each row insert into log(what) values (concat('au ', old.c, '>', new.c))$$
create trigger bd before delete on t for each row insert into log(what) values (concat('bd ', old.a))$$
create trigger ad after delete on t for each row insert into log(what) values (concat('ad ', old.b))$$
create trigger bi before insert on t for each row insert into log(what) values (concat('bi ', new.a))$$
create trigger ai after insert on t for each row insert into log(what) values (concat('ai ', new.a))$$
update t set b = 'x' where a = 1$$
select row_count()$$
update t set a = a + 10 order by a desc$$
select * from t$$
update t, u set t.b = u.d, u.d = 5 where t.a = u.a + 10$$
select * from t order by a$$
delete from t where a = 11$$
insert into t values (12, 'dup', 0) on duplicate key update b = 'dup2'$$
insert into t values (12, 'dup2', 0) on duplicate key update b = 'dup2'$$
replace into t values (12, 'rep', 7)$$
replace into t values (20, 'new', 8)$$
delete t from t join u on t.a = u.a + 11$$
select * from t order by a$$
select * from log$$
create trigger bad before delete on t for each row set new.a = 1$$
create trigger stop before delete on t for each row signal sqlstate '45000' set message_text = 'no'$$
delete from t$$
select count(*) from t$$
create trigger selfu before update on u for each row update u set d = 1$$
update u set d = 2$$
create procedure pu(n int) begin update t set c = c + n; delete from u where a = n; select row_count(); end$$
drop trigger selfu$$
call pu(1)$$
call pu(2)$$
create view v as select a, b from t where a > 5$$
create trigger onv before insert on v for each row set @a = 1$$
create view v2 as select into_nothing from t$$
show create trigger nosuch$$
drop table t, u$$
drop database programs$$
create database programs$$
use programs$$
create table t (a int, b int) engine=memory$$
create table u (a tinyint) engine=memory$$
insert into t values (1, 10), (2, 20)$$
create function maxa() returns int reads sql data return (select max(a) from t)$$
create function addu(n int) returns int deterministic modifies sql data begin insert into u values (n); return n; end$$
create function narrow(n int) returns tinyint deterministic return n$$
insert into t select a + maxa(), b from t$$
insert into t values (maxa() + 1, addu(5))$$
update t set b = addu(a) where a = 1$$
select count(*), max(a), max(b) from t$$
select * from u$$
create trigger tbi before insert on t for each row set new.b = (select count(*) from t) + maxa()$$
insert into t (a) select a + 10 from t$$
select * from t order by a$$
create trigger tad after delete on t for each row insert into u values (old.a)$$
lock tables t write$$
delete from t where a > 10$$
select count(*) from u$$
insert into t values (20, 1)$$
unlock tables$$
lock tables t read$$
select a from u$$
drop trigger tad$$
unlock tables$$
drop trigger tad$$
create temporary table tmp (a int) engine=memory$$
create function oftmp() returns int reads sql data return (select count(*) from tmp)$$
select oftmp()$$
select oftmp() from tmp$$
create function dropstmp() returns int deterministic modifies sql data begin drop temporary table tmp; return 1; end$$
insert into tmp values (dropstmp())$$
create view v as select maxa() m, a from t$$
show create view v$$
select * from v where a = 1$$
drop function maxa$$
select * from v$$
insert into t values (30, 30)$$
set sql_mode = ''$$
create function narrow2(n int) returns tinyint deterministic return n$$
select narrow2(1000) as x$$
show warnings$$
set sql_mode = default$$
select narrow(1000)$$
create procedure prows() select 1$$
create procedure ddl() create table w (a int)$$
create function frow() returns int reads sql data begin call prows(); return 1; end$$
create function fddl() returns int deterministic modifies sql data begin call ddl(); return 1; end$$
select frow()$$
select fddl()$$
create procedure sets(out x int) set x = 7$$
drop trigger tbi$$
create trigger tbi before insert on t for each row call sets(new.b)$$
create trigger tai after insert on t for each row call sets(new.b)$$
insert into t values (40, 40)$$
drop trigger tai$$
insert into t values (40, 40)$$
select * from t where a = 40$$
create trigger other.x before insert on t for each row set @a = 1$$
show create trigger other.x$$
drop trigger if exists other.x$$
create procedure badview() create view w as select @a$$
create procedure badview(x int) create view w as select x$$
prepare s from 'create procedure p() select 1'$$
prepare s from 'signal sqlstate "45000"'$$
select narrow(), 1$$
select narrow(1, 2)$$
select statement_digest('SELECT 1'), statement_digest_text('SELECT 1')$$
select statement_digest('SELECT 1, 2, -3, NULL, ''a'' FROM t'), statement_digest_text('SELECT 1, 2, -3, NULL, ''a'' FROM t')$$
select statement_digest('SELECT a-1, -1, - -1, a + -1.5, (-1), (a-1) FROM t1 ORDER BY 1, b, 2 DESC'), statement_digest_text('SELECT a-1, -1, - -1, a + -1.5, (-1), (a-1) FROM t1 ORDER BY 1, b, 2 DESC')$$
select statement_digest('SELECT a FROM t1 WHERE a IN (1, 2, 3) AND b IN (4) AND (a,b) IN ((1,2),(3,4)) GROUP BY 1 WITH ROLLUP'), statement_digest_text('SELECT a FROM t1 WHERE a IN (1, 2, 3) AND b IN (4) AND (a,b) IN ((1,2),(3,4)) GROUP BY 1 WITH ROLLUP')$$
select statement_digest('SELECT a FROM t GROUP BY ROLLUP(1)'), statement_digest_text('SELECT a FROM t GROUP BY ROLLUP(1)')$$
select statement_digest('INSERT INTO t1 VALUES (1), (2), (3)'), statement_digest_text('INSERT INTO t1 VALUES (1), (2), (3)')$$
select statement_digest('INSERT INTO t1 VALUES (1,2), (3,4), (5,6)'), statement_digest_text('INSERT INTO t1 VALUES (1,2), (3,4), (5,6)')$$
select statement_digest('INSERT INTO t1 VALUES (1,a), (3,4)'), statement_digest_text('INSERT INTO t1 VALUES (1,a), (3,4)')$$
select statement_digest('SELECT /*+ NO_BKA(t1@qb) MAX_EXECUTION_TIME(100) SET_VAR(sort_buffer_size = 16M) QB_NAME(`a b`) */ * FROM t1'), statement_digest_text('SELECT /*+ NO_BKA(t1@qb) MAX_EXECUTION_TIME(100) SET_VAR(sort_buffer_size = 16M) QB_NAME(`a b`) */ * FROM t1')$$
select statement_digest('SELECT /*+ */ 1'), statement_digest_text('SELECT /*+ */ 1')$$
select statement_digest('SELECT `a``b`, "x", @v, @@global.max_connections, 0x12, b''1'', 1.5e3, 12345678901234567890'), statement_digest_text('SELECT `a``b`, "x", @v, @@global.max_connections, 0x12, b''1'', 1.5e3, 12345678901234567890')$$
select statement_digest('CREATE USER u@localhost IDENTIFIED BY ''x'''), statement_digest_text('CREATE USER u@localhost IDENTIFIED BY ''x''')$$
select statement_digest('SELECT !a || b && c <> d != e FROM t'), statement_digest_text('SELECT !a || b && c <> d != e FROM t')$$
select statement_digest('SELECT CASE a WHEN 1 THEN -1 ELSE +2 END, INTERVAL(1,2,3) FROM t;'), statement_digest_text('SELECT CASE a WHEN 1 THEN -1 ELSE +2 END, INTERVAL(1,2,3) FROM t;')$$
select statement_digest('UPDATE t SET a = NULL, b = 1 WHERE c IS NULL LIMIT 10, 20'), statement_digest_text('UPDATE t SET a = NULL, b = 1 WHERE c IS NULL LIMIT 10, 20')$$
select statement_digest('SELECT a -> ''$.x'', a ->> ''$.y'' FROM t'), statement_digest_text('SELECT a -> ''$.x'', a ->> ''$.y'' FROM t')$$
select statement_digest('SELECT date''2000-01-01'', _latin1''a'', N''b'', ? FROM t'), statement_digest_text('SELECT date''2000-01-01'', _latin1''a'', N''b'', ? FROM t')$$
select statement_digest('CREATE PROCEDURE p() BEGIN DECLARE x INT DEFAULT -1; SET x := 1; END'), statement_digest_text('CREATE PROCEDURE p() BEGIN DECLARE x INT DEFAULT -1; SET x := 1; END')$$
select statement_digest('WITH c AS (SELECT 1) SELECT * FROM c'), statement_digest_text('WITH c AS (SELECT 1) SELECT * FROM c')$$
select statement_digest('SELECT sum(a) OVER (PARTITION BY 1 ORDER BY 2) FROM t'), statement_digest_text('SELECT sum(a) OVER (PARTITION BY 1 ORDER BY 2) FROM t')$$
select statement_digest('SELECT a FROM t ORDER BY 99999999999'), statement_digest_text('SELECT a FROM t ORDER BY 99999999999')$$
select statement_digest('SELECT äöü, `日本` FROM t'), statement_digest_text('SELECT äöü, `日本` FROM t')$$
select statement_digest('selec 1')$$
select statement_digest_text(concat('selec', ' 1'))$$
select statement_digest(null)$$
select statement_digest('')$$
select statement_digest_text(_binary'select 1')$$
select statement_digest()$$
drop database programs$$
create database programs$$
use programs$$
create event e1 on schedule every '1:30' hour_minute starts '2037-01-01 00:00:00' ends '2037-06-01 12:00:00' comment 'it''s' do set @a = 1$$
show create event e1$$
create event e1 on schedule every 1 day do set @a = 1$$
create event if not exists e1 on schedule every 1 day do set @a = 1$$
show warnings$$
alter event e1 on completion preserve rename to e2 disable$$
show create event e2$$
alter event e2 on schedule at '2037-02-03 04:05:06' do begin select 1; select 2; end$$
show create event e2$$
alter event e2 rename to E2$$
alter event e2 rename to nosuchdb.e2$$
alter event e9 disable$$
alter event e2 on schedule every 2 week starts '2037-01-01' ends '2036-01-01'$$
alter event e2 on schedule every 2 quarter starts '2037-01-01' enable comment ''$$
show create event e2$$
create event past on schedule at '2001-01-01 00:00:00' do set @a = 1$$
show warnings$$
show create event past$$
create event past on schedule at '2001-01-01 00:00:00' on completion preserve do set @a = 1$$
show warnings$$
show create event past$$
create event bad on schedule every 5 microsecond do set @a = 1$$
create event bad on schedule every -5 minute do set @a = 1$$
create event bad on schedule every 0 minute do set @a = 1$$
create event bad on schedule at null do set @a = 1$$
create event bad on schedule at 'never' do set @a = 1$$
create event sub on schedule every (select 1) minute do set @a = 1$$
create event bad on schedule every (select max(a) from nosuch) minute do set @a = 1$$
drop event sub$$
create event bad on schedule every 1 day starts '2037-01-01' ends '2037-01-01' do set @a = 1$$
create event bad on schedule every 1 day do select nosuch(1, 2$$
create table t (a int) engine=memory$$
lock tables t read$$
create event bad on schedule every 1 day do set @a = 1$$
unlock tables$$
drop event if exists bad$$
drop event if exists bad$$
show warnings$$
drop event bad$$
drop event e2$$
drop event past$$
create procedure pc1(a int, out b int, inout c varchar(9)) begin set b = a * 2; set c = concat(c, a); select a, b, c; end$$
create procedure pc2() select 1$$
prepare s from 'call nope(1)'$$
prepare s from 'call pc1(1)'$$
prepare s from 'call pc1(1, 2, 3)'$$
execute s$$
prepare s from 'call pc1(?, @b, @c)'$$
set @a = 4, @c = 'x'$$
execute s using @a$$
select @a, @b, @c$$
prepare s from 'call pc1(?, ?, ?)'$$
set @b = null, @c = 'y'$$
execute s using @a, @b, @c$$
select @a, @b, @c$$
set @a = '5z'$$
execute s using @a, @b, @c$$
prepare s from 'call pc1(?, ?, concat(?))'$$
execute s using @b, @b, @c$$
prepare s from 'call pc2()'$$
execute s$$
drop procedure pc2$$
execute s$$
create procedure pc2(x int) select x$$
execute s$$
prepare s from 'call pc2((select nosuch))'$$
prepare s from 'call pc2((1, 2))'$$
prepare s from 'call pc2((select ?))'$$
execute s using @b$$
deallocate prepare s$$
drop procedure pc1$$
drop procedure pc2$$
CREATE TABLE ce_o (id INT PRIMARY KEY, cust INT, total INT, status VARCHAR(10)) engine=memory$$
INSERT INTO ce_o VALUES (1,1,10,'new'), (2,2,20,'paid'), (3,2,30,'new')$$
CREATE PROCEDURE ce_1(s VARCHAR(10)) WITH a AS (SELECT cust, total FROM ce_o WHERE status = s) SELECT * FROM a x JOIN a y USING (cust)$$
CALL ce_1('new')$$
CALL ce_1('paid')$$
CREATE PROCEDURE ce_2(total INT) WITH a AS (SELECT id, total * 2 AS d FROM ce_o) SELECT * FROM a x JOIN a y USING (id)$$
CALL ce_2(1)$$
CALL ce_2(NULL)$$
CREATE PROCEDURE ce_3(x INT) BEGIN DECLARE y INT DEFAULT 1; DECLARE z INT DEFAULT 2; BEGIN DECLARE x INT DEFAULT 7; DECLARE y INT DEFAULT x + 1; WITH a AS (SELECT x, y, z) SELECT * FROM a p, a q, a r; END; WITH a AS (SELECT x, y, z) SELECT * FROM a p, a q; END$$
CALL ce_3(5)$$
CREATE PROCEDURE ce_4(n INT) WITH a AS (SELECT id FROM ce_o ORDER BY id LIMIT n), b AS (SELECT id + n AS i FROM a), c AS (SELECT MAX(i) m FROM b UNION ALL SELECT MIN(i) FROM b) SELECT * FROM c x, c y, a ORDER BY 1, 2, 3$$
CALL ce_4(2)$$
CREATE PROCEDURE ce_5(n INT) WITH RECURSIVE r AS (SELECT n AS i UNION ALL SELECT i + n FROM r WHERE i < n * 3) SELECT x.i, y.i FROM r x JOIN r y ON x.i = y.i + n$$
CALL ce_5(4)$$
CREATE PROCEDURE ce_6(n INT) WITH a AS (WITH b AS (SELECT n v) SELECT p.v + q.v AS w FROM b p, b q) SELECT * FROM a x, a y$$
CALL ce_6(6)$$
CREATE PROCEDURE ce_7(n INT) BEGIN DECLARE r INT; DECLARE c CURSOR FOR WITH a AS (SELECT id FROM ce_o WHERE id > n) SELECT (SELECT COUNT(*) FROM a) * 10 + id FROM a ORDER BY id; OPEN c; FETCH c INTO r; SELECT r; CLOSE c; END$$
CALL ce_7(1)$$
CREATE FUNCTION ce_f(c INT) RETURNS INT READS SQL DATA RETURN (WITH a AS (SELECT total FROM ce_o WHERE cust = c) SELECT MAX(total) + (SELECT COUNT(*) FROM a) FROM a)$$
SELECT ce_f(1), ce_f(2), ce_f(3)$$
CREATE TRIGGER ce_t BEFORE INSERT ON ce_o FOR EACH ROW BEGIN DECLARE v INT; WITH a AS (SELECT total FROM ce_o WHERE cust = NEW.cust) SELECT MAX(total) + (SELECT COUNT(*) FROM a) INTO v FROM a; SET NEW.total = v; END$$
INSERT INTO ce_o VALUES (4, 2, 0, 'x'), (5, 1, 0, 'x')$$
SELECT * FROM ce_o$$
CREATE TRIGGER ce_u BEFORE UPDATE ON ce_o FOR EACH ROW SET NEW.status = (WITH a AS (SELECT CONCAT(OLD.id, '-', NEW.total) s) SELECT CONCAT(x.s, y.s) FROM a x, a y)$$
UPDATE ce_o SET total = 1 WHERE id = 5$$
SELECT * FROM ce_o WHERE id = 5$$
CREATE PROCEDURE ce_8(n INT) BEGIN WITH a AS (SELECT n && 1 AS v) SELECT x.v FROM a x, a y; SHOW WARNINGS; END$$
CALL ce_8(1)$$
CREATE PROCEDURE ce_9(n INT) WITH a AS (SELECT m FROM ce_o) SELECT * FROM a x, a y$$
CALL ce_9(1)$$
CREATE PROCEDURE ce_w(n INT) BEGIN UPDATE ce_o JOIN (WITH a AS (SELECT id FROM ce_o WHERE id < n) SELECT x.id FROM a x JOIN a y USING (id)) d USING (id) SET ce_o.total = n; INSERT INTO ce_o (id) WITH a AS (SELECT n AS v) SELECT x.v + y.v FROM a x, a y; END$$
CALL ce_w(3)$$
SELECT * FROM ce_o$$
WITH a AS (SELECT 1 && 1 AS x) SELECT p.x FROM a p JOIN a q JOIN a r$$
SHOW WARNINGS$$
WITH a AS (SELECT 1 x), b AS (SELECT p.x FROM a p, a q, a r, a s, a t, a u, a v, a w, a y, a z, a k), c AS (SELECT p.x FROM b p, b q, b r, b s, b t, b u, b v), d AS (SELECT p.x FROM c p, c q, c r, c s) SELECT 1 FROM d p, d q, d r, d s$$
WITH a AS (WITH b AS (SELECT 1 v) SELECT p.v + q.v AS w FROM b p, b q) SELECT * FROM a x, a y$$
DROP PROCEDURE ce_1$$
DROP PROCEDURE ce_2$$
DROP PROCEDURE ce_3$$
DROP PROCEDURE ce_4$$
DROP PROCEDURE ce_5$$
DROP PROCEDURE ce_6$$
DROP PROCEDURE ce_7$$
DROP PROCEDURE ce_8$$
DROP PROCEDURE ce_9$$
DROP PROCEDURE ce_w$$
DROP FUNCTION ce_f$$
DROP TABLE ce_o$$
CREATE TABLE cu_t (id INT PRIMARY KEY, d DECIMAL(10,2), d2 DECIMAL(10,2), f FLOAT, dt DATETIME(3), e ENUM('a','b'), b BIT(9), x VARCHAR(300), y YEAR, bi VARBINARY(5)) engine=memory$$
INSERT INTO cu_t VALUES (1, 10.10, NULL, 1.5, '2020-01-02 03:04:05.678', 'b', 5, REPEAT('x', 300), 2001, x'00ff'), (2, 55.55, NULL, 0.1, NULL, NULL, NULL, NULL, NULL, NULL), (3, -7.77, NULL, -1e10, '1999-12-31', 'a', 511, '', 1999, '')$$
CREATE PROCEDURE cu_1() BEGIN DECLARE v1, v2, v3, v4, v5, v6 VARCHAR(50); DECLARE k CURSOR FOR SELECT AVG(d), AVG(DISTINCT d), SUM(d2), COALESCE(MAX(d2), 0), SUM(d) / 3, STD(d) FROM cu_t; OPEN k; FETCH k INTO v1, v2, v3, v4, v5, v6; SELECT v1, v2, v3, v4, v5, v6; CLOSE k; END$$
CALL cu_1()$$
CREATE PROCEDURE cu_2() BEGIN DECLARE v1, v2, v3, v4, v5, v6 VARCHAR(50); DECLARE done INT DEFAULT 0; DECLARE k CURSOR FOR SELECT COALESCE(d2, 0), IFNULL(d2, 7), IF(id = 1, d, 0), CASE WHEN id > 1 THEN d ELSE 0 END, d * 1.5, f FROM cu_t ORDER BY id; DECLARE CONTINUE HANDLER FOR NOT FOUND SET done = 1; OPEN k; l: LOOP FETCH k INTO v1, v2, v3, v4, v5, v6; IF done THEN LEAVE l; END IF; SELECT v1, v2, v3, v4, v5, v6; END LOOP; CLOSE k; OPEN k; FETCH k INTO v1, v2, v3, v4, v5, v6; SELECT v1, v6; END$$
CALL cu_2()$$
CREATE PROCEDURE cu_3() BEGIN DECLARE v1, v2, v3, v4, v5, v6, v7 VARCHAR(500); DECLARE v8 JSON; DECLARE done INT DEFAULT 0; DECLARE k CURSOR FOR SELECT dt, e, b + 0, JSON_ARRAY(id, d), CONCAT(LENGTH(x), 'n'), y, HEX(bi), JSON_ARRAY(id, d) FROM cu_t ORDER BY id DESC; DECLARE EXIT HANDLER FOR NOT FOUND SELECT 'end'; OPEN k; LOOP FETCH k INTO v1, v2, v3, v4, v5, v6, v7, v8; SELECT v1, v2, v3, v4, v5, v6, v7, v8, JSON_TYPE(v8); END LOOP; END$$
CALL cu_3()$$
CREATE PROCEDURE cu_4() BEGIN DECLARE a INT; DECLARE b DATE; DECLARE n INT DEFAULT 0; DECLARE k CURSOR FOR SELECT x, dt FROM cu_t ORDER BY id; DECLARE EXIT HANDLER FOR NOT FOUND SELECT n, a, b; DECLARE CONTINUE HANDLER FOR SQLEXCEPTION BEGIN GET DIAGNOSTICS CONDITION 1 @m = MESSAGE_TEXT; SELECT @m; SET n = n + 1; END; OPEN k; LOOP FETCH k INTO a, b; SELECT a, b; END LOOP; END$$
CALL cu_4()$$
CREATE PROCEDURE cu_5() BEGIN DECLARE a, b INT; DECLARE k CURSOR FOR SELECT id FROM cu_t; OPEN k; FETCH k INTO a, b; END$$
CALL cu_5()$$
CREATE PROCEDURE cu_6() BEGIN DECLARE a INT; DECLARE k CURSOR FOR SELECT id FROM cu_t WHERE id > 5; OPEN k; BEGIN DECLARE CONTINUE HANDLER FOR NOT FOUND SELECT 'none'; FETCH k INTO a; FETCH k INTO a; END; CLOSE k; CLOSE k; END$$
CALL cu_6()$$
CREATE PROCEDURE cu_7(n INT) BEGIN DECLARE a INT; DECLARE v VARCHAR(40); DECLARE k CURSOR FOR SELECT id + n, AVG(d) FROM cu_t GROUP BY id UNION SELECT 9, 1 ORDER BY 1 DESC; OPEN k; FETCH k INTO a, v; FETCH k INTO a, v; IF n > 0 THEN CALL cu_7(n - 1); END IF; SELECT n, a, v; FETCH k INTO a, v; SELECT n, a, v; END$$
SET max_sp_recursion_depth = 3$$
CALL cu_7(2)$$
CREATE FUNCTION cu_f(n INT) RETURNS VARCHAR(50) READS SQL DATA BEGIN DECLARE v, w VARCHAR(50) DEFAULT ''; DECLARE k CURSOR FOR SELECT IFNULL(d2, 0) FROM cu_t WHERE id <= n; DECLARE EXIT HANDLER FOR NOT FOUND RETURN v; OPEN k; LOOP FETCH k INTO w; SET v = CONCAT(v, w, ';'); END LOOP; END$$
SELECT id, cu_f(id) FROM cu_t ORDER BY id$$
DROP PROCEDURE cu_1$$
DROP PROCEDURE cu_2$$
DROP PROCEDURE cu_3$$
DROP PROCEDURE cu_4$$
DROP PROCEDURE cu_5$$
DROP PROCEDURE cu_6$$
DROP PROCEDURE cu_7$$
DROP FUNCTION cu_f$$
DROP TABLE cu_t$$
drop database programs$$
