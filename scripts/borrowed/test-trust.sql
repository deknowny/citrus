-- Run in an isolated pool after trust.sql, native.sql and runtime-offers.sql.
begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version) values
 ('retry','garvis-fixture',repeat('a',40),'test',repeat('b',40)),
 ('gpu','local:element-duel-demo',repeat('a',40),'test',repeat('b',40));
insert into borrowed.admissions values
 ('garvis-fixture','docs.links','borrowed'),
 ('garvis-fixture','misc.clippy','rust');
insert into citrus.jobs(run,check_name,requires,resource_class) values
 ('retry','docs.links','{}','heavy'),('retry','misc.clippy','{}','cargo'),
 ('retry','webapp.types','{web}','heavy'),('gpu','game.godot-render','{godot}','heavy');
insert into borrowed.offers(run,check_name,pack,exe)
 select run,check_name,'pack','pin' from citrus.jobs;
select borrowed.take_slot(0,0,0,true,'fixture');
select borrowed.take_slot(8,2,0,true,'fixture') is not null;
set local role citrus_borrowed;
do $$
declare a text; b text;
begin
    assert not has_function_privilege('borrowed.take_job(int,boolean,text)','execute');
    a := borrowed.take_slot(8,2,1,true,'fixture')->>'ticket';
    assert a is not null;
    assert borrowed.report_slot(a,'fail',4.5,8,2);
    assert not borrowed.report_slot(a,'pass',5,8,2);
    assert borrowed.take_slot(8,2,1,true,'fixture') is null;
end $$;
reset role;
do $$
begin
    assert (select state='queued' and result is null and agent is null
            from citrus.jobs where run='retry' and check_name='docs.links');
    assert exists(select from borrowed.unreliable where run='retry' and check_name='docs.links'
        and seconds=4.5 and retry_on_home);
    -- A MacBook failure alone keeps the admission until machome decides.
    assert exists(select from borrowed.admissions where repo='garvis-fixture' and check_name='docs.links');
    assert not exists(select from citrus.events where run='retry' and line like '%status=FAIL%');
    update citrus.jobs set state='claimed',agent='different-agent'
        where run='retry' and check_name='docs.links';
    assert not found;
    update citrus.jobs set state='claimed',agent='machome'
        where run='retry' and check_name='docs.links';
    assert found;
    update citrus.jobs set state='done',result='passed'
        where run='retry' and check_name='docs.links' and agent='machome';
    assert found;
    -- machome passed the job the MacBook failed: the failure was the MacBook's.
    assert not exists(select from borrowed.admissions where repo='garvis-fixture' and check_name='docs.links');
    assert exists(select from citrus.events where run='retry' and agent='machome'
        and line like '%docs.links: machome passed after a MacBook failure%');
end $$;
-- misc.clippy fails on the MacBook and then on machome: the check's own failure.
select set_config('fixture.ticket',(select i.ticket::text from borrowed.inputs i
    join citrus.jobs j using(run,check_name)
    where j.run='retry' and j.check_name='misc.clippy' and j.state='claimed'),true) is not null;
set local role citrus_borrowed;
do $$
begin
    assert borrowed.report_slot(current_setting('fixture.ticket'),'fail',3,8,2);
end $$;
reset role;
do $$
begin
    assert (select state='queued' and agent is null from citrus.jobs
            where run='retry' and check_name='misc.clippy');
    update citrus.jobs set state='claimed',agent='machome'
        where run='retry' and check_name='misc.clippy';
    update citrus.jobs set state='done',result='failed'
        where run='retry' and check_name='misc.clippy' and agent='machome';
    assert found;
    assert exists(select from borrowed.admissions where repo='garvis-fixture' and check_name='misc.clippy');
    -- A cancelled or local result never revokes.
    assert (select count(*) from borrowed.admissions where repo='garvis-fixture')=1;
end $$;
rollback;
