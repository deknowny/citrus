-- Additive migration after pool.sql. Home alone stages approved commits and
-- names. The borrowed login can fetch only its current ticket's two blobs.
begin;
create or replace function borrowed.report(token text, action text, elapsed real)
returns boolean language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare
    a constant text := 'macbook';
    job record;
begin
    perform pg_advisory_xact_lock(74658);
    select j.run,j.check_name,r.state,r.repo into job from citrus.jobs j
      join borrowed.inputs i using(run,check_name) join citrus.runs r on r.id=j.run
      where i.ticket=token::uuid and j.agent=a and j.state='claimed'
      for update of j;
    if not found then return false; end if;
    if action='beat' then
        if job.state <> 'open' then return false; end if;
        update citrus.agents set seen=now() where name=a and seen>now()-interval '45 seconds';
        return found;
    end if;
    if job.state <> 'open' then
        update citrus.jobs set state='done',result='cancelled',finished=now()
          where run=job.run and check_name=job.check_name;
    -- A VM job and an Android build (android.sql) may take an hour.
    elsif action in ('pass','fail') and elapsed between 0 and (case when job.check_name in
        ('build-android','android-apk') or exists(select from
        borrowed.inputs vi where vi.ticket=token::uuid and vi.vm) then 3600 else 900 end) and exists
        (select from citrus.agents where name=a and seen>now()-interval '45 seconds') then
        if action='fail' then
            insert into borrowed.unreliable(run,check_name,ticket,agent,seconds,retry_on_home)
                values(job.run,job.check_name,token::uuid,a,elapsed,job.repo not like 'local:%')
                on conflict (run,check_name) do nothing;
        end if;
        -- The admission stays until machome passes the same job: a failure
        -- there too is the check's own (trust.sql, revoke_on_home_pass).
        if action='fail' and job.repo not like 'local:%' then
            update citrus.jobs set state='queued',agent=null,claimed=null,finished=null,
                result=null,seconds=null,output=null,requires=array_remove(requires,'borrowed')
                where run=job.run and check_name=job.check_name;
            insert into citrus.events(run,agent,line) values(job.run,a,
                'CITRUS_STAGE '||job.check_name||': unreliable MacBook result; retry on machome');
            perform pg_notify('citrus_jobs',job.run);
        else
            update citrus.jobs set state='done',
                result=case action when 'pass' then 'passed' else 'failed' end,
                finished=now(),seconds=elapsed where run=job.run and check_name=job.check_name;
            insert into citrus.events(run,agent,line) values(job.run,a,
                'CITRUS_TARGET target='||job.check_name||' status='||upper(action)||' seconds='||elapsed);
        end if;
    else
        -- Give Home the retry, including when a tool is missing on the laptop.
        update citrus.jobs set state='queued',claimed=null,agent=null
          where run=job.run and check_name=job.check_name;
        insert into citrus.events(run,agent,line) values(job.run,a,
          'CITRUS_STAGE borrowed agent returned '||job.check_name||' to queue');
        perform pg_notify('citrus_jobs',job.run);
    end if;
    update citrus.agents set running=0,seen=now() where name=a;
    perform pg_notify('citrus_events',job.run);
    return true;
end $$;

create table if not exists borrowed.packs (
    digest text, part int, data bytea not null, primary key(digest,part)
);
create table if not exists borrowed.offers (
    run text, check_name text, pack text not null, exe text not null,
    primary key(run,check_name),
    foreign key(run,check_name) references citrus.jobs on delete cascade
);
alter table borrowed.offers add column if not exists capacity_retry boolean not null default false;
-- A snapshot many jobs share, sent once: `pack` then holds only what differs from it (citrus#247).
alter table borrowed.offers add column if not exists base text;
-- Only brokers named here put a base and a difference together. An older one, also after a
-- rollback, is never offered a difference.
create table if not exists borrowed.base_versions (version text primary key);
alter table borrowed.offers add column if not exists capacity_returns int not null default 0;
alter table borrowed.offers add column if not exists vm_assets text check (vm_assets ~ '^[0-9a-f]{64}$');
-- The virtual machine's job scripts do not join a base and a difference.
alter table borrowed.offers drop constraint if exists offers_base_native;
alter table borrowed.offers add constraint offers_base_native check (base is null or vm_assets is null);
-- Home periodically offers at most the free slots to the laptop first.
-- Remember original requirements and relinquish the preference on claim,
-- expiry or loss of eligibility. Never reserve a release, a retry or a DB suite.
create table if not exists borrowed.preference (
    run text, check_name text, original text[] not null, until_at timestamptz not null,
    primary key(run, check_name),
    foreign key(run,check_name) references citrus.jobs on delete cascade
);
revoke all on borrowed.preference from public,citrus_borrowed;
create or replace function borrowed.prefer_native() returns void
language plpgsql set search_path=pg_catalog,pg_temp as $$
declare available integer;
begin
    perform pg_advisory_xact_lock(74658);
    select greatest(0,slots-running) into available from citrus.agents
    where name='macbook' and state='ready' and seen>now()-interval '20 seconds';
    update citrus.jobs j set requires=p.original from borrowed.preference p
    where j.run=p.run and j.check_name=p.check_name
      and j.requires=array_append(p.original,'borrowed')
        and (p.until_at<=now() or coalesce(available,0)=0 or j.state<>'queued'
             or not exists(select from citrus.runs r join borrowed.admissions x on x.repo=r.repo
                           where r.id=j.run and x.check_name=j.check_name));
    available:=coalesce(available,0)-(select count(*) from borrowed.preference p
        join citrus.jobs j using(run,check_name)
        where j.state='queued' and j.requires=array_append(p.original,'borrowed'));
    if available<=0 then return; end if;
    with picks as (
        select j.run,j.check_name,j.requires from borrowed.offers o
        join citrus.jobs j using(run,check_name) join citrus.runs r on r.id=j.run
        join citrus.agents a on a.name='macbook'
        join borrowed.admissions x on x.repo=r.repo and x.check_name=j.check_name
        where o.vm_assets is null and r.state='open' and j.state='queued'
          and (j.resource_class='cargo' or (j.resource_class='heavy'
               and ('web'=any(j.requires) or 'android'=any(j.requires))))
          and r.priority<50 and r.priority<>20 and j.outputs='{}' and j.requires <@ a.labels
          and x.label=any(a.labels)
          and not exists(select from borrowed.unreliable u where u.run=j.run and u.check_name=j.check_name)
          and not ('borrowed'=any(j.requires)) and j.check_name not like '%.db'
          and not exists(select from borrowed.inputs i where i.run=j.run and i.check_name=j.check_name)
          and not exists(select from borrowed.preference p where p.run=j.run and p.check_name=j.check_name)
        order by r.priority desc, (j.resource_class='cargo') desc, r.created, j.check_name limit available for update of j skip locked
    ), reserved as (
        insert into borrowed.preference select run,check_name,requires,now()+interval '25 seconds'
        from picks returning *
    )
    update citrus.jobs j set requires=array_append(j.requires,'borrowed') from reserved p
    where j.run=p.run and j.check_name=p.check_name;
end $$;
revoke all on function borrowed.prefer_native() from public,citrus_borrowed;

-- Multiple slots share an agent heartbeat. A healthy sibling must not keep
-- an abandoned ticket alive. Legacy workers still use the one-lease API.
alter table borrowed.inputs add column if not exists worker_slot int;
alter table borrowed.inputs add column if not exists last_beat timestamptz;
-- borrowed.report above reads it; runtime-offers.sql fills it.
alter table borrowed.inputs add column if not exists vm boolean not null default false;

create or replace function borrowed.expire_slots() returns void
language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare stale uuid;
begin
    for stale in select i.ticket from borrowed.inputs i join citrus.jobs j using(run,check_name)
        where j.agent='macbook' and j.state='claimed' and i.last_beat < now()-interval '45 seconds'
    loop
        perform borrowed.report(stale::text,'return',0);
    end loop;
end $$;
revoke all on function borrowed.expire_slots() from public,citrus_borrowed;

create or replace function borrowed.report_slot(token text, action text, elapsed real,
        cpus_in int default null, slots_in int default null)
returns boolean language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare ok boolean;
begin
    perform pg_advisory_xact_lock(74658);
    perform borrowed.expire_slots();
    ok:=borrowed.report(token,action,elapsed);
    if action='beat' and ok then
        update borrowed.inputs set last_beat=now() where ticket=token::uuid;
    end if;
    -- A lost lane is not an executor failure: the attempt is given back, up to five
    -- times, and never again in the last lane, the first one a contraction takes
    -- (29.12: a database suite lost it twice and waited for good). Never re-offer
    -- on a pause, expiry, ordinary failure or invalid capacity report.
    if ok and action='return' and (cpus_in,slots_in) in ((2,1),(4,1),(6,1),(8,1),(8,2),(8,3),(13,1),(13,2),(13,3)) then
        with retry as (
            update borrowed.offers o set capacity_retry=true,capacity_returns=o.capacity_returns+1
            from borrowed.inputs i join citrus.jobs j using(run,check_name)
            where i.ticket=token::uuid and i.worker_slot>=slots_in
              and o.run=i.run and o.check_name=i.check_name and o.capacity_returns<5
              and j.state='queued' and j.agent is null and j.resource_class='cargo'
            returning o.run,o.check_name
        )
        delete from borrowed.inputs i using retry r
        where i.run=r.run and i.check_name=r.check_name and i.ticket=token::uuid;
    end if;
    -- A drop can leave all remaining slots busy, with no poll to publish capacity.
    if ok and (cpus_in,slots_in) in ((0,0),(2,1),(4,1),(6,1),(8,1),(8,2),(8,3),(13,1),(13,2),(13,3),(13,4)) then
        update citrus.agents set share=cpus_in,budget=cpus_in,slots=slots_in where name='macbook';
    end if;
    update citrus.agents set running=(select count(*) from citrus.jobs
        where agent='macbook' and state='claimed') where name='macbook';
    return ok;
end $$;

create or replace function borrowed.take_slot(cpus_in int, slots_in int, lane int, web boolean,
        ver text, render_outputs boolean, android boolean)
returns jsonb language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare
    tags text[] := '{aarch64,mac,macos,builder,borrowed,rust}';
    job record;
    lease uuid := gen_random_uuid();
    busy int;
begin
    if cpus_in is null or cpus_in not in (0,2,4,6,8,13) or slots_in is null or lane is null
       or slots_in < (cpus_in>0)::int or slots_in > (case cpus_in
          when 13 then 4 when 8 then 3 when 0 then 0 else 1 end)
       or lane < -1 or (lane=-1 and slots_in>1) or lane >= greatest(1,slots_in) then return null; end if;
    if web and exists(select from borrowed.admissions where label='web') then
        tags:=tags || '{web,node,pnpm}'::text[];
    end if;
    -- The broker reports an installed toolchain (native/android/ready).
    if android and exists(select from borrowed.admissions where label='android') then
        tags:=tags || '{android}'::text[];
    end if;
    if lane>=0 then
        select tags || coalesce(array_agg(distinct label), '{}') into tags
        from borrowed.admissions where label in ('godot','postgres-native');
    end if;
    perform pg_advisory_xact_lock(74658);
    perform borrowed.expire_slots();
    select count(*) into busy from citrus.jobs where agent='macbook' and state='claimed';
    if busy>0 and (slots_in<=1 or exists(
        select from citrus.jobs j left join borrowed.inputs i using(run,check_name)
        where j.agent='macbook' and j.state='claimed' and i.worker_slot is null
    )) then return null; end if;
    insert into citrus.agents(name,labels,cpus,share,budget,slots,version,running)
        values('macbook',tags,14,cpus_in,cpus_in,slots_in,ver,busy)
        on conflict(name) do update set labels=excluded.labels,cpus=excluded.cpus,share=cpus_in,
        budget=cpus_in,slots=excluded.slots,seen=now(),running=busy,version=ver,
        -- The pool's sweep marks an agent silent for an hour gone; a fresh slot request
        -- revives it like the native heartbeat does. Draining stays draining.
        state=case when citrus.agents.state='gone' then 'ready' else citrus.agents.state end;
    if busy>=slots_in or exists(
        select from citrus.jobs j join borrowed.inputs i using(run,check_name)
        where j.agent='macbook' and j.state='claimed' and i.worker_slot=lane
    ) then return null; end if;
    if not exists(select from citrus.agents where name='macbook' and state='ready') then return null; end if;
    select o.*,r.commit_sha,r.version,r.profile into job
      from borrowed.offers o join citrus.jobs j using(run,check_name)
      join citrus.runs r on r.id=j.run
      join borrowed.admissions x on x.repo=r.repo and x.check_name=j.check_name
      where o.vm_assets is null and j.state='queued' and r.state='open' and j.requires <@ tags
        and x.label=any(tags)
        and r.priority<50 and r.priority<>20
        and not (o.capacity_retry and lane>=3)
        and (o.base is null or exists(select from borrowed.base_versions b where b.version=ver))
        and not exists(select from borrowed.unreliable u where u.run=j.run and u.check_name=j.check_name)
        and ((j.outputs='{}' and j.check_name<>'game.godot-render') or (render_outputs and lane>=0
            and r.repo='local:element-duel-demo' and j.check_name='game.godot-render'
            and j.outputs='{c-woodcut-cast.png,c-woodcut-impact.png,c-woodcut.mp4}'))
        and not exists(select from borrowed.inputs i
            where i.run=j.run and i.check_name=j.check_name)
        -- An Android build runs alone (14.12): it starts only on an idle MacBook, and nothing
        -- else starts beside it, so the load of other pool jobs never makes the probe preempt
        -- it after a 700 MB snapshot transfer.
        and (j.check_name not in ('build-android','android-apk') or busy=0)
        and not exists(select from citrus.jobs a where a.agent='macbook' and a.state='claimed'
              and a.check_name in ('build-android','android-apk'))
      order by r.priority desc, ('borrowed'=any(j.requires)) desc,
        (j.resource_class='cargo') desc nulls last,r.created,j.check_name limit 1 for update of j skip locked;
    if not found then return null; end if;
    insert into borrowed.inputs(run,check_name,files,argv,ticket,worker_slot,last_beat)
        values(job.run,job.check_name,'{}','{native}',lease,
               case when lane>=0 then lane end,case when lane>=0 then now() end);
    update citrus.jobs set state='claimed', agent='macbook',claimed=now(),
        requires=coalesce((select p.original from borrowed.preference p where
            p.run=job.run and p.check_name=job.check_name and array_append(p.original,'borrowed')=requires),requires)
      where run=job.run and check_name=job.check_name;
    update citrus.agents set running=busy+1 where name='macbook';
    insert into citrus.events(run,agent,line) values(job.run,'macbook','CITRUS_RUNNING'),
      (job.run,'macbook','CITRUS_STAGE macbook runs '||job.check_name);
    return jsonb_build_object('ticket',lease,'pack',job.pack,'exe',job.exe,'base',job.base,
        'head',job.commit_sha,'pin',job.version,'profile',job.profile,'target',job.check_name);
end $$;
create or replace function borrowed.take_slot(cpus_in int, slots_in int, lane int, web boolean,
        ver text, render_outputs boolean)
returns jsonb language sql security definer set search_path=pg_catalog,pg_temp as $$
    select borrowed.take_slot(cpus_in,slots_in,lane,web,ver,render_outputs,false)
$$;
create or replace function borrowed.take_slot(cpus_in int, slots_in int, lane int, web boolean, ver text)
returns jsonb language sql security definer set search_path=pg_catalog,pg_temp as $$
    select borrowed.take_slot(cpus_in,slots_in,lane,web,ver,false)
$$;
create or replace function borrowed.take_native(cpus_in int, web boolean, ver text)
returns jsonb language sql security definer set search_path=pg_catalog,pg_temp as $$
    select borrowed.take_slot(cpus_in,(cpus_in>0)::int,-1,web,ver)
$$;
revoke all on function borrowed.take_slot(int,int,int,boolean,text),
    borrowed.take_slot(int,int,int,boolean,text,boolean),
    borrowed.take_slot(int,int,int,boolean,text,boolean,boolean),
    borrowed.report_slot(text,text,real,int,int) from public;
grant execute on function borrowed.take_slot(int,int,int,boolean,text),
    borrowed.take_slot(int,int,int,boolean,text,boolean),
    borrowed.take_slot(int,int,int,boolean,text,boolean,boolean),
    borrowed.report_slot(text,text,real,int,int) to citrus_borrowed;
create or replace function borrowed.part(token text, digest_in text, n int)
returns bytea language sql security definer set search_path=pg_catalog,pg_temp as $$
    select p.data from borrowed.inputs i join borrowed.offers o using(run,check_name)
      join citrus.jobs j using(run,check_name) join citrus.runs r on r.id=j.run
      join borrowed.packs p on p.digest in(o.pack,o.exe,o.base)
      where i.ticket=token::uuid and j.agent='macbook' and j.state='claimed'
        and r.state='open' and p.digest=digest_in and p.part=n
$$;
revoke all on function borrowed.take_native(int,boolean,text),borrowed.part(text,text,int) from public;
grant execute on function borrowed.take_native(int,boolean,text),borrowed.part(text,text,int) to citrus_borrowed;
commit;
