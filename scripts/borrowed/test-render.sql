-- Apply pool.sql, trust.sql, native.sql and render.sql to an isolated test database.
begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version)
values ('test-render','local:element-duel-demo',repeat('a',40),'test',repeat('b',40)),
       ('test-other','local:other',repeat('a',40),'test',repeat('b',40));
insert into citrus.jobs(run,check_name,outputs)
values ('test-render','game.godot-render','{c-woodcut-cast.png,c-woodcut-impact.png,c-woodcut.mp4}'),
       ('test-other','game.godot-render','{c-woodcut-cast.png,c-woodcut-impact.png,c-woodcut.mp4}');
insert into borrowed.offers(run,check_name,pack,exe)
select run,check_name,repeat('c',64),repeat('d',64) from citrus.jobs where run like 'test-%';
insert into borrowed.admissions values
 ('local:element-duel-demo','game.godot-render','godot');

set local role citrus_borrowed;
do $$
declare
    ticket text;
    png bytea := decode('89504e470d0a1a0a','hex');
    mp4 bytea := decode('0000000c667479706d703432','hex');
begin
    assert borrowed.take_slot(4,1,0,false,'fixture') is null;
    assert not borrowed.finish_render(gen_random_uuid()::text,1,png,png,mp4);
    ticket := borrowed.take_slot(4,1,0,false,'fixture',true)->>'ticket';
    assert ticket is not null;
    assert not borrowed.finish_render(ticket,1,null,png,mp4);
    assert not borrowed.finish_render(ticket,1,png,png,'bad'::bytea);
    assert not borrowed.finish_render(ticket,1,decode(repeat('00',8388609),'hex'),png,mp4);
    assert borrowed.finish_render(ticket,1,png,png,mp4);
    assert not borrowed.finish_render(ticket,1,png,png,mp4);
    assert borrowed.take_slot(4,1,0,false,'fixture',true) is null;
    assert not has_table_privilege('borrowed.renders','select');
    assert not has_table_privilege('borrowed.renders','insert');
end $$;
reset role;
do $$
begin
    assert (select result='passed' from citrus.jobs where run='test-render');
    assert (select state='queued' from citrus.jobs where run='test-other');
    assert (select count(*)=1 from borrowed.renders where run='test-render');
end $$;
rollback;
