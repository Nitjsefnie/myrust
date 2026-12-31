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
