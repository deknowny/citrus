-- Borrowed MacBook routing (16.12). Source of truth for the live functions in the
-- pool database (schema borrowed). Apply: psql -v ON_ERROR_STOP=1 -1 -f routing.sql
--
-- Before: prefer_native reserved only priority<50 cargo jobs (and heavy web/android),
-- and take_slot admitted release-priority (50) jobs only for four named checks. Most
-- merge-queue/release Rust checks therefore never reached the MacBook, which idled
-- while Mac Home queued cargo/heavy for 40+ minutes.
-- After: every admitted cargo/heavy job is reserved for a free MacBook slot for 90 s,
-- at any priority except the legacy release value 20. A MacBook failure still
-- re-queues on Mac Home, and a Home pass revokes the admission (report, trust.sql).

CREATE OR REPLACE FUNCTION borrowed.prefer_native()
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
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
          and j.resource_class in ('cargo','heavy')
          and r.priority<>20 and j.outputs='{}' and j.requires <@ a.labels
          and x.label=any(a.labels)
          and not exists(select from borrowed.unreliable u where u.run=j.run and u.check_name=j.check_name)
          and not ('borrowed'=any(j.requires))
           and (j.check_name not like '%.db' or (x.label='postgres-native' and r.image is null))
          and not exists(select from borrowed.inputs i where i.run=j.run and i.check_name=j.check_name)
          and not exists(select from borrowed.preference p where p.run=j.run and p.check_name=j.check_name)
        order by r.priority desc, (j.resource_class='cargo') desc, r.created, j.check_name limit available for update of j skip locked
    ), reserved as (
        insert into borrowed.preference select run,check_name,requires,now()+interval '90 seconds'
        from picks returning *
    )
    update citrus.jobs j set requires=array_append(j.requires,'borrowed') from reserved p
    where j.run=p.run and j.check_name=p.check_name;
end$function$;

CREATE OR REPLACE FUNCTION borrowed.take_slot(cpus_in integer, slots_in integer, lane integer, web boolean, ver text, render_outputs boolean, android boolean)
 RETURNS jsonb
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
declare
    tags text[] := '{aarch64,mac,macos,builder,borrowed,rust}';
    job record;
    lease uuid := gen_random_uuid();
    busy int;
begin
    if cpus_in is null or cpus_in not in (0,2,4,6,8,13) or slots_in is null or lane is null
       or slots_in < (cpus_in>0)::int or slots_in > (case cpus_in
          when 13 then 3 when 8 then 2 when 0 then 0 else 1 end)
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
    -- MacBook heavy is enabled by the lead; cache had 80 GiB free on 16.12.
    if lane>=0 then
        tags:=tags || '{heavy}'::text[];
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
        on conflict(name) do update set labels=excluded.labels ||
            case when borrowed.macbook_docker_recent() or exists(select from citrus.jobs a join borrowed.inputs i using(run,check_name)
                    where a.agent='macbook' and a.state='claimed' and i.vm)
                then '{docker}'::text[] else '{}'::text[] end,
        cpus=excluded.cpus,share=cpus_in,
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
        and r.priority<>20 and (r.image is null or j.check_name not like '%.db')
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
        -- 16.12 day (lead): an Android build of a higher priority drains the MacBook — nothing
        -- else starts while it waits for the idle MacBook it needs.
        and (j.check_name in ('build-android','android-apk') or not exists(
              select from borrowed.offers ao join citrus.jobs aj using(run,check_name)
              join citrus.runs ar on ar.id=aj.run
              where aj.state='queued' and ar.state='open' and ar.priority>r.priority
                and aj.check_name in ('build-android','android-apk')))
      -- 16.12 day: within a priority the MacBook's few slots go to Rust, database and Android
      -- work first; a light docs/contract check (label borrowed) returns to Home after the
      -- 90 s reservation instead of holding a MacBook slot while Home compiles.
      order by r.priority desc, (j.check_name in ('build-android','android-apk')) desc, (x.label<>'borrowed') desc,
        ('borrowed'=any(j.requires)) desc,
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
    return jsonb_build_object('ticket',lease,'pack',job.pack,'exe',job.exe,
        'head',job.commit_sha,'pin',job.version,'profile',job.profile,'target',job.check_name);
end$function$;

CREATE OR REPLACE FUNCTION borrowed.report(token text, action text, elapsed real)
 RETURNS boolean
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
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
        borrowed.inputs vi where vi.ticket=token::uuid and vi.vm) then 3600 else 2400 end) and exists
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
end$function$;

-- Admissions: checks proven on the MacBook's offline profile (4 days of results),
-- for every alias of the Garvis repository. Web checks need registry metadata the
-- offline pnpm store lacks (ERR_PNPM_NO_OFFLINE_META); Python checks need tomllib,
-- the sandbox has only the system Python 3.9. Those stay on Mac Home.
delete from borrowed.admissions a
 where a.repo in ('/Users/ianeus/citrus-pool/garvis.git','git@github.com:deknowny/garvis.git','/Users/ianeus/Code/garvis')
   and (a.label='web' or a.check_name in ('ops.garvis-joint-manifests','pipeline.syntax'));
insert into borrowed.admissions(repo,check_name,label)
select repo, check_name, label from
  unnest(array['/Users/ianeus/citrus-pool/garvis.git','git@github.com:deknowny/garvis.git','/Users/ianeus/Code/garvis']) repo,
  (values
    ('misc.clippy','rust'),('misc.unit','rust'),('userbot.clippy','rust'),('rust.fmt','rust'),
    ('vault.unit','rust'),('kycok.unit','rust'),('lattevpn.unit','rust'),('treasury-signer.unit','rust'),
    ('confvpn.unit','rust'),('clyer.unit','rust'),('owner-hub-relay.unit','rust'),
    ('mt3s.clippy','rust'),('mt3s.unit','rust'),('mthell.unit','rust'),('mthell.calls-unit','rust'),
    ('mthell.media-unit','rust'),('mthell.relay-unit','rust'),('mthell.sync-unit','rust'),
    ('mthell.tl-unit','rust'),('mthell.tde2e-unit','rust'),('mthell.tooling-unit','rust'),
    ('telenok.connlab-unit','rust'),('od416.stand-build','rust'),
    ('backend.db','postgres-native'),('userbot.db','postgres-native'),('clyer.db','postgres-native'),
    ('telenok.server','postgres-native'),('backend.db-native','postgres-native'),
    ('userbot.db-native','postgres-native'),('migrations.indexes-db','postgres-native'),
    ('userbot.release-db','postgres-native'),('mt3s.campaign-progress-native','postgres-native'),
    ('docs.lint','borrowed'),('docs.links','borrowed'),
    -- 16.12 day: pass under the sandbox's system Python 3.9 or run only Citrus itself.
    ('docs.features','borrowed'),('citrus.plan-tests','borrowed'),('citrus.config','borrowed'),
    ('ci.test-db-service-limit','borrowed')
  ) v(check_name,label)
on conflict do nothing;

-- Hold at creation (16.12 evening): Mac Home claimed every new Rust job within
-- 0.1-0.3 s of its insert, while the stager offers a MacBook pack only on its next
-- 30 s pass, so prefer_native never saw a queued job (mthell.unit, mthell.relay-unit
-- went to Home at load 11 with the MacBook ready at load 0.1). An admitted
-- cargo/heavy job is now reserved for a free MacBook slot the moment it is queued,
-- for 150 s; prefer_native releases it to Home when the time runs out, the MacBook
-- leaves or the admission is revoked, as for its own reservations.
CREATE OR REPLACE FUNCTION borrowed.hold_new_for_macbook()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
declare free integer;
begin
    if new.state<>'queued' or coalesce(new.resource_class,'') not in ('cargo','heavy') or new.outputs<>'{}'
       or 'borrowed'=any(new.requires) then
        return null;
    end if;
    select greatest(0,a.slots-a.running) into free from citrus.agents a
     where a.name='macbook' and a.state='ready' and a.seen>now()-interval '20 seconds'
       and new.requires <@ a.labels;
    free:=coalesce(free,0)-(select count(*) from borrowed.preference p
        join citrus.jobs j using(run,check_name)
        where j.state='queued' and j.requires=array_append(p.original,'borrowed'));
    if free<=0 then return null; end if;
    if not exists(select from citrus.runs r
        join borrowed.admissions x on x.repo=r.repo and x.check_name=new.check_name
        join citrus.agents a on a.name='macbook' and x.label=any(a.labels)
        where r.id=new.run and r.state='open' and r.priority<>20 and x.label<>'docker'
          and (new.check_name not like '%.db' or (x.label='postgres-native' and r.image is null))
          and (r.image is null or new.check_name not in (
              'pipeline.syntax','backend.db','userbot.db','userbot.release-db','migrations.indexes-db',
              'clyer.db','telenok.server','test','pool','lint','docs','doctor','build')))
       or exists(select from borrowed.unreliable u where u.run=new.run and u.check_name=new.check_name) then
        return null;
    end if;
    insert into borrowed.preference values (new.run,new.check_name,new.requires,now()+interval '150 seconds')
    on conflict do nothing;
    update citrus.jobs set requires=array_append(requires,'borrowed')
     where run=new.run and check_name=new.check_name and state='queued';
    return null;
exception when others then
    -- Routing is an optimisation: never fail the run's insert.
    return null;
end$function$;
drop trigger if exists borrowed_hold_new on citrus.jobs;
create trigger borrowed_hold_new after insert on citrus.jobs
    for each row execute function borrowed.hold_new_for_macbook();
