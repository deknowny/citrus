-- Only in a test db with the v12 pool tables and no workers.
begin;
insert into borrowed.policy values ('test','rust-check','{cargo,check,--locked,--bins}','{Cargo.toml}');
insert into citrus.runs(id,repo,commit_sha,ref_name,version,created,priority)
select id,'test','test','test','test',now()-interval '30 seconds',priority
from (values('release',50),('a',10),('b',0),('x',0)) as r(id,priority);
insert into citrus.jobs(run,check_name,requires)
select id,'rust-check',case when id='x' then '{xcode}' else '{macos}' end::text[]
from citrus.runs where repo='test';
insert into citrus.jobs(run,check_name) values ('a','build-ios');
insert into borrowed.inputs(run,check_name,files,argv)
select run,check_name,jsonb_build_object('id',run),'{cargo,check,--locked,--bins}' from citrus.jobs;
set local role citrus_borrowed;
do $$
declare ticket text; second_ticket text;
begin
    if has_schema_privilege('citrus','usage') or
       has_table_privilege('borrowed.results','insert') or
       has_table_privilege('borrowed.blobs','update') or
       has_table_privilege('borrowed.policy','select') then
        raise exception 'excessive privilege';
    end if;
    if borrowed.take_job(14,true,'test') is not null or borrowed.take_job(9,false,'test') is not null then
        raise exception 'excessive CPU budget';
    end if;
    ticket := borrowed.take_job(8,false,'test')->>'ticket';
    if ticket is null or borrowed.take_job(8,false,'test') is not null or
       not borrowed.report(ticket,'beat',1) or not borrowed.report(ticket,'return',1) then
        raise exception 'exclusive claim and release';
    end if;
    second_ticket := borrowed.take_job(8,false,'test')->>'ticket';
    if second_ticket is null or borrowed.report(ticket,'pass',1) or
       not borrowed.report(second_ticket,'pass',1) or
       borrowed.take_job(8,false,'test') is not null then
        raise exception 'ticket fencing or routing';
    end if;
    if borrowed.take_job(13,true,'test') is not null then
        raise exception 'Xcode work offered';
    end if;
end $$;
reset role;
do $$
begin
    if (select count(*) from citrus.jobs where state='queued' and agent is null and claimed is null)<>4
       or (select count(*) from citrus.jobs where state='done' and result='passed' and run='b')<>1
       or not exists(select from citrus.agents where share=13 and slots=1 and labels @> '{rust,borrowed}' and not labels && '{xcode,release}') then
        raise exception 'unexpected queue state';
    end if;
end $$;
rollback;
