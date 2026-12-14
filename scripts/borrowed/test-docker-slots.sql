-- Run in an isolated pool after trust.sql, native.sql, runtime-offers.sql and docker-slots.sql.
-- Two Docker Desktop jobs, one per broker slot, never more than the agent's slots.
begin;
insert into citrus.agents(name,labels,slots,state) values('macbook','{borrowed}',2,'ready')
    on conflict(name) do update set slots=2,state='ready',running=0;
insert into citrus.runs(id,repo,commit_sha,ref_name,version,image) values
 ('dock','garvis-fixture',repeat('a',40),'test',repeat('b',40),'{"context":"."}');
insert into borrowed.admissions values
 ('garvis-fixture','a.unit','docker'),('garvis-fixture','b.unit','docker'),
 ('garvis-fixture','c.unit','docker');
insert into citrus.jobs(run,check_name,requires,resource_class) values
 ('dock','a.unit','{}','heavy'),('dock','b.unit','{}','heavy'),('dock','c.unit','{}','heavy');
insert into borrowed.offers(run,check_name,pack,exe,vm_assets)
 select run,check_name,'pack','pin',repeat('c',64) from citrus.jobs where run='dock';
set local role citrus_borrowed;
do $$
declare a jsonb; b jsonb;
begin
    assert borrowed.take_docker(8,'fixture',2) is null;
    a := borrowed.take_docker(8,'fixture',0);
    assert a is not null;
    -- One job per slot.
    assert borrowed.take_docker(8,'fixture',0) is null;
    b := borrowed.take_docker(8,'fixture',1);
    assert b is not null and b->>'target' <> a->>'target';
    -- Both slots busy: the third job waits.
    assert borrowed.take_docker(8,'fixture',1) is null;
end $$;
reset role;
do $$
begin
    assert (select count(*) from borrowed.inputs i join citrus.jobs j using(run,check_name)
            where j.run='dock' and j.state='claimed' and j.agent='macbook' and i.vm)=2;
    assert (select array_agg(worker_slot order by worker_slot) from borrowed.inputs where run='dock')='{0,1}';
    assert (select state='queued' from citrus.jobs where run='dock' and check_name='c.unit');
end $$;
-- A single-slot agent takes one Docker job in total.
update citrus.agents set slots=1 where name='macbook';
update citrus.jobs set state='queued',agent=null,claimed=null where run='dock';
delete from borrowed.inputs where run='dock';
set local role citrus_borrowed;
do $$
begin
    assert borrowed.take_docker(8,'fixture',0) is not null;
    assert borrowed.take_docker(8,'fixture',1) is null;
end $$;
reset role;
rollback;
