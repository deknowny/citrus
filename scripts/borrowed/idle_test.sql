-- Scenarios of 21.12 for idle.sql, on a throwaway copy of the pool's schema:
--   pg_dump -s <pool> | psql <copy>; psql <copy> -f idle.sql; psql -v ON_ERROR_STOP=1 -f idle_test.sql <copy>
-- Everything runs in one transaction and is rolled back.
begin;
do $$
declare repo text := '/Users/ianeus/citrus-pool/garvis.git'; t text; got jsonb; n int;
begin
    if (select count(*) from citrus.runs)>0 then raise exception 'not an empty copy of the pool'; end if;
    insert into borrowed.admissions(repo,check_name,label) values
        (repo,'mthell.unit','rust'),(repo,'rust.fmt','rust'),(repo,'lane.offload','rust') on conflict do nothing;
    insert into citrus.agents(name,labels,cpus,slots,running,load,state,seen) values
        ('machome','{aarch64,mac,macos,builder,web,android}',11,4,4,40,'ready',now()),
        ('macbook','{aarch64,mac,macos,builder,borrowed,rust,heavy}',14,2,2,0,'ready',now());
    update citrus.agents set budget=8,share=8 where name='macbook';
    insert into citrus.runs(id,repo,commit_sha,ref_name,version,requester,priority)
        select 'r-'||i,repo,repeat('a',40),'x',repeat('b',40),'test',0 from generate_series(1,9) i;

    -- 1. A hot Home leaves work to the MacBook though both of its slots are busy: at most 2*slots.
    insert into citrus.jobs(run,check_name,requires,resource_class)
        select 'r-'||i,'mthell.unit','{}','cargo' from generate_series(1,5) i;
    select count(*) into n from citrus.jobs where 'borrowed'=any(requires);
    if n<>4 then raise exception 'hot Home: held %, expected 4', n; end if;
    perform borrowed.prefer_native();
    select count(*) into n from citrus.jobs where 'borrowed'=any(requires);
    if n<>4 then raise exception 'hot Home: a hold was released early, % left', n; end if;

    -- 2. The holds end: by time, when Home cools down, and when the MacBook leaves.
    update borrowed.preference set until_at=now()-interval '1 second' where run='r-1';
    perform borrowed.prefer_native();
    if exists(select from citrus.jobs where run='r-1' and 'borrowed'=any(requires)) then raise exception 'expired hold kept'; end if;
    update citrus.agents set seen=now()-interval '5 minutes' where name='macbook';
    perform borrowed.prefer_native();
    if exists(select from citrus.jobs where 'borrowed'=any(requires)) then raise exception 'MacBook gone, hold kept'; end if;
    update citrus.agents set seen=now() where name='macbook';
    update citrus.agents set load=3 where name='machome';
    insert into citrus.jobs(run,check_name,requires,resource_class) values ('r-6','mthell.unit','{}','cargo');
    if exists(select from citrus.jobs where run='r-6' and 'borrowed'=any(requires)) then
        raise exception 'cool Home: held for a busy MacBook'; end if;
    delete from citrus.jobs;

    -- 3. A returned check gets a second ticket; a MacBook-only one ends after the second return.
    insert into citrus.jobs(run,check_name,requires,resource_class) values ('r-7','lane.offload','{borrowed}','cargo');
    insert into borrowed.offers(run,check_name,pack,exe) values ('r-7','lane.offload','p','e');
    got:=borrowed.take_slot(8,2,0,false,'v',false,false);
    if got is null then raise exception 'first ticket refused'; end if;
    -- 60 s without a heartbeat (hot Home, slow link) keeps the lease now; 130 s returns it.
    update borrowed.inputs set last_beat=now()-interval '60 seconds';
    perform borrowed.expire_slots();
    if (select state from citrus.jobs where run='r-7')<>'claimed' then raise exception 'lease lost after 60 s'; end if;
    update borrowed.inputs set last_beat=now()-interval '130 seconds';
    perform borrowed.expire_slots();
    if (select state from citrus.jobs where run='r-7')<>'queued' then raise exception 'silent lease kept'; end if;
    got:=borrowed.take_slot(8,2,0,false,'v',false,false);
    if got is null then raise exception 'no second ticket after a return'; end if;
    perform borrowed.report_slot(got->>'ticket','return',0,8,2);
    if (select state||'/'||result from citrus.jobs where run='r-7') is distinct from 'done/cancelled' then
        raise exception 'MacBook-only check waits for nobody'; end if;

    -- 4. rust.fmt fails for good on the MacBook; a compiled check still gets Home's second opinion.
    insert into citrus.jobs(run,check_name,requires,resource_class) values
        ('r-8','rust.fmt','{}','cargo'),('r-9','mthell.unit','{}','cargo');
    insert into borrowed.offers(run,check_name,pack,exe) values ('r-8','rust.fmt','p','e'),('r-9','mthell.unit','p','e');
    for i in 0..1 loop
        got:=borrowed.take_slot(8,2,i,false,'v',false,false);
        if got is null then raise exception 'slot % took nothing', i; end if;
        perform borrowed.report_slot(got->>'ticket','fail',30,8,2);
    end loop;
    select string_agg(check_name||'='||state||'/'||coalesce(result,'-'),' ' order by check_name) into t
        from citrus.jobs where run in ('r-8','r-9');
    if t<>'mthell.unit=queued/- rust.fmt=done/failed' then raise exception 'verdicts: %', t; end if;

    -- 5. A label the project declared is kept: the MacBook's failure ends the check. A hold
    -- of ours is not a declaration, and Home still gives its second opinion.
    delete from citrus.jobs;
    update citrus.agents set load=3 where name='machome';
    insert into citrus.jobs(run,check_name,requires,resource_class) values
        ('r-1','mthell.unit','{borrowed}','cargo'),('r-2','mthell.unit','{borrowed}','cargo');
    insert into borrowed.preference(run,check_name,original,until_at) values
        ('r-2','mthell.unit','{}',now()+interval '10 minutes')
        on conflict (run,check_name) do update set until_at=excluded.until_at;
    insert into borrowed.offers(run,check_name,pack,exe) values ('r-1','mthell.unit','p','e'),('r-2','mthell.unit','p','e');
    for i in 0..1 loop
        got:=borrowed.take_slot(8,2,i,false,'v',false,false);
        if got is null then raise exception 'declared label: slot % took nothing', i; end if;
        perform borrowed.report_slot(got->>'ticket','fail',30,8,2);
    end loop;
    select string_agg(run||'='||state||'/'||coalesce(result,'-')||'/'||array_to_string(requires,','),' ' order by run) into t
        from citrus.jobs where run in ('r-1','r-2');
    if t<>'r-1=done/failed/borrowed r-2=queued/-/' then raise exception 'declared label: %', t; end if;

    -- 6. A release's own checks stay free for Home, at insert and on the later passes
    -- (26.12 19:23: held at the end of the MacBook's queue for 27 minutes).
    delete from citrus.jobs;
    update citrus.agents set load=40 where name='machome';
    update citrus.runs set priority=case id when 'r-1' then 1000 when 'r-2' then 50 when 'r-3' then 20 else 0 end;
    insert into citrus.jobs(run,check_name,requires,resource_class)
        select 'r-'||i,'mthell.unit','{}','cargo' from generate_series(1,4) i;
    insert into borrowed.offers(run,check_name,pack,exe)
        select 'r-'||i,'mthell.unit','p','e' from generate_series(1,4) i on conflict do nothing;
    perform borrowed.prefer_native();
    select string_agg(run,' ' order by run) into t from citrus.jobs where 'borrowed'=any(requires);
    if t is distinct from 'r-4' then raise exception 'release gate: held %', t; end if;
end $$;
rollback;
\echo idle.sql: all scenarios passed
