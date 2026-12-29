-- On an isolated pool after pool.sql, trust.sql and native.sql.
begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version) values
 ('test-native','test','abc','test','pin');
insert into citrus.jobs(run,check_name,requires) values
 ('test-native','docker','{docker}'),('test-native','web.unit','{web}'),
 ('test-native','docs.links','{}');
insert into borrowed.admissions values ('test','docs.links','borrowed'),('test','web.unit','web');
insert into borrowed.packs values ('tree',0,'pack'),('pin',0,'executable'),('foreign',0,'private');
insert into borrowed.offers(run,check_name,pack,exe) select run,check_name,'tree','pin' from citrus.jobs where run='test-native';
set local role citrus_borrowed;
do $$
declare j jsonb; t text;
begin
    assert borrowed.take_native(0,true,'standby') is null;
    assert borrowed.take_native(9,true,'v') is null;
    assert borrowed.take_native(3,true,'v') is null;
    j:=borrowed.take_native(4,false,'v');
    assert j->>'target'='docs.links';
    t:=j->>'ticket';
    assert borrowed.part(t,'tree',0)='pack'::bytea;
    assert borrowed.part(t,'foreign',0) is null;
    assert borrowed.take_native(8,true,'v') is null;
    assert borrowed.take_native(0,true,'standby') is null;
    assert borrowed.report(t,'return',1);
    assert borrowed.part(t,'tree',0) is null;
    assert borrowed.take_native(8,false,'v') is null;
    j:=borrowed.take_native(13,true,'v');
    assert j->>'target'='web.unit';
    assert borrowed.report(j->>'ticket','pass',1);
end $$;
reset role;
do $$
begin
    assert exists(select from citrus.jobs where run='test-native' and check_name='docs.links'
                  and state='queued' and agent is null);
end $$;
rollback;

begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version) values
 ('parallel','test','abc','test','pin');
insert into citrus.jobs(run,check_name) select 'parallel','docs.'||n from generate_series(1,8) n;
insert into borrowed.admissions select 'test',check_name,'postgres-native' from citrus.jobs where run='parallel';
insert into borrowed.offers(run,check_name,pack,exe) select run,check_name,'tree','pin' from citrus.jobs where run='parallel';
set local role citrus_borrowed;
do $$
declare a text; b text; c text;
begin
    assert not has_function_privilege('borrowed.expire_slots()','execute');
    assert borrowed.take_slot(4,2,0,false,'v') is null;
    assert borrowed.take_slot(8,4,0,false,'v') is null;
    assert borrowed.take_slot(13,5,0,false,'v') is null;
    assert borrowed.take_slot(13,3,3,false,'v') is null;
    assert borrowed.take_slot(13,4,4,false,'v') is null;
    assert borrowed.take_slot(8,3,3,false,'v') is null;
    a:=borrowed.take_slot(8,2,0,false,'v')->>'ticket';
    assert a is not null;
    assert borrowed.take_slot(8,2,0,false,'v') is null;
    b:=borrowed.take_slot(8,2,1,false,'v')->>'ticket';
    assert b is not null and a<>b;
    assert borrowed.take_native(8,false,'v') is null;
    c:=borrowed.take_slot(13,3,2,false,'v')->>'ticket';
    assert c is not null;
    assert borrowed.report_slot(c,'pass',1);
    assert borrowed.report_slot(a,'beat',1);
end $$;
reset role;
do $$
declare a text; b text;
begin
    assert (select running=2 and labels @> '{postgres-native,rust}' and not labels && '{docker,xcode,release}' from citrus.agents where name='macbook');
    update borrowed.inputs set last_beat=now()-interval '50 seconds'
        where worker_slot=1 returning ticket into b;
    select ticket into a from borrowed.inputs where worker_slot=0;
    assert borrowed.report_slot(a,'beat',1);
    assert not borrowed.report_slot(b,'pass',1);
    assert (select running=1 from citrus.agents where name='macbook');
    assert borrowed.report_slot(a,'return',1);
    assert (select count(*) from citrus.jobs where run='parallel' and state='queued')=7;
    assert (select running=0 from citrus.agents where name='macbook');
end $$;
rollback;

begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version,priority) values
 ('prefer','test','abc','test','pin',40),
 ('prefer-release','test','abc','test','pin',50),
 ('prefer-legacy-release','test','abc','test','pin',20);
update citrus.runs set image = '{"dockerfile":"deploy/ci/runner.Dockerfile"}'::jsonb where id='prefer';
insert into citrus.jobs(run,check_name,resource_class) values
 ('prefer','docs.links','heavy'),('prefer','misc.clippy','cargo'),('prefer','userbot.clippy','cargo'),
 ('prefer-release','rust.check','cargo'),('prefer-legacy-release','rust.check','cargo');
insert into borrowed.admissions select distinct 'test',check_name,'rust' from citrus.jobs where run like 'prefer%';
insert into borrowed.packs values ('tree',0,'pack'),('pin',0,'executable');
do $$
declare j jsonb;
begin
    perform borrowed.take_slot(8,2,0,false,'v');
    insert into borrowed.offers(run,check_name,pack,exe) select run,check_name,'tree','pin' from citrus.jobs where run like 'prefer%';
    perform borrowed.prefer_native();
    assert (select count(*) from citrus.jobs where run='prefer' and 'borrowed'=any(requires))=2;
    assert not exists(select from citrus.jobs where run like 'prefer-%' and 'borrowed'=any(requires));
    delete from borrowed.offers where run like 'prefer-%';
    j:=borrowed.take_slot(8,2,0,false,'v');
    assert j->>'target'='misc.clippy';
    assert borrowed.report_slot(j->>'ticket','return',1);
    update borrowed.preference set until_at=now()-interval '1 second';
    perform borrowed.prefer_native();
    assert not exists(select from citrus.jobs where run='prefer' and 'borrowed'=any(requires));
end $$;
rollback;

begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version) values
 ('shrink','test','abc','test','pin');
insert into citrus.jobs(run,check_name,resource_class) values ('shrink','misc.clippy','cargo');
insert into borrowed.admissions values ('test','misc.clippy','rust');
insert into borrowed.offers(run,check_name,pack,exe) values ('shrink','misc.clippy','tree','pin');
set local role citrus_borrowed;
do $$
declare a text; b text;
begin
    a:=borrowed.take_slot(8,2,1,false,'v')->>'ticket';
    assert a is not null;
    assert borrowed.report_slot(a,'return',1,4,1);
    b:=borrowed.take_slot(8,2,1,false,'v')->>'ticket';
    assert b is not null and a<>b;
    assert not borrowed.report_slot(a,'pass',1,8,2);
    assert borrowed.report_slot(b,'return',1,4,1);
    for n in 3..5 loop  -- five lost lanes are forgiven, the sixth is not
        b:=borrowed.take_slot(8,2,1,false,'v')->>'ticket';
        assert b is not null, 'attempt '||n||' not given back';
        assert borrowed.report_slot(b,'return',1,4,1);
    end loop;
    b:=borrowed.take_slot(8,2,1,false,'v')->>'ticket';
    assert borrowed.report_slot(b,'return',1,4,1);
    assert borrowed.take_slot(4,1,0,false,'v') is null;
end $$;
reset role;
rollback;

begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version) values
 ('last-lane','test','abc','test','pin');
insert into citrus.jobs(run,check_name,resource_class) values ('last-lane','misc.clippy','cargo');
insert into borrowed.admissions values ('test','misc.clippy','rust');
insert into borrowed.packs values ('tree',0,'pack'),('pin',0,'executable'),('shared',0,'snapshot'),('foreign',0,'private');
insert into borrowed.offers(run,check_name,pack,exe,base) values ('last-lane','misc.clippy','tree','pin','shared');
insert into borrowed.base_versions values ('v');
set local role citrus_borrowed;
do $$
declare j jsonb; t text;
begin
    assert borrowed.take_slot(13,4,3,false,'older') is null;  -- it could not join a difference
    j:=borrowed.take_slot(13,4,3,false,'v'); t:=j->>'ticket';
    assert j->>'base'='shared';
    assert borrowed.part(t,'shared',0)='snapshot'::bytea;
    assert borrowed.part(t,'foreign',0) is null;
    assert borrowed.report_slot(t,'return',1,8,3);
    assert borrowed.take_slot(13,4,3,false,'v') is null;  -- not in the last lane again
    assert borrowed.take_slot(13,4,2,false,'v') is not null;
end $$;
reset role;
rollback;

begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version) values
 ('verdict','test','abc','test','pin');
insert into citrus.jobs(run,check_name) values ('verdict','webapp.types');
insert into borrowed.admissions values ('test','webapp.types','web');
insert into borrowed.offers(run,check_name,pack,exe) values ('verdict','webapp.types','tree','pin');
set local role citrus_borrowed;
do $$
declare t text;
begin
    t:=borrowed.take_slot(8,2,0,true,'v')->>'ticket';
    assert t is not null;
    assert borrowed.report_slot(t,'fail',4.5,8,2);
    assert not borrowed.report_slot(t,'pass',5,8,2);
end $$;
reset role;
do $$
begin
    assert (select state='queued' and result is null and agent is null
            from citrus.jobs where run='verdict');
    assert exists(select from borrowed.unreliable where run='verdict' and seconds=4.5 and retry_on_home);
    assert exists(select from citrus.events where run='verdict' and line like '%retry on machome%');
end $$;
rollback;

-- The pool marks a silent agent gone after an hour; the next slot request revives it.
begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version) values
 ('revive','test','abc','test','pin');
insert into citrus.jobs(run,check_name) values ('revive','docs.links');
insert into borrowed.admissions values ('test','docs.links','borrowed');
insert into borrowed.packs values ('tree',0,'pack'),('pin',0,'executable');
insert into borrowed.offers(run,check_name,pack,exe) values ('revive','docs.links','tree','pin');
insert into citrus.agents(name,labels,cpus,share,budget,slots,version,running,state)
    values('macbook','{borrowed}',14,0,0,0,'v',0,'gone');
set local role citrus_borrowed;
do $$
begin
    assert borrowed.take_slot(4,1,0,false,'v')->>'target'='docs.links';
end $$;
reset role;
update citrus.agents set state='draining' where name='macbook';
do $$
begin
    assert borrowed.take_slot(0,0,-1,false,'v') is null;
    assert (select state from citrus.agents where name='macbook')='draining';
end $$;
rollback;
