-- The MacBook idles beside a hot Mac Home (21.12). Applied after routing.sql; these
-- definitions replace its report, prefer_native and hold_new_for_macbook.
-- Apply: psql -v ON_ERROR_STOP=1 -1 -f scripts/borrowed/idle.sql
-- Causes and evidence: docs/borrowed-routing.md, "21.12".

-- A release's own checks (priority 1000, 50 from older versions, 20 from the oldest) are never
-- reserved for the MacBook: 26.12 six of them waited 27 minutes at the end of its queue.

-- Home is hot when its 1-minute load is over 1.5 per CPU and it already has checks.
CREATE OR REPLACE FUNCTION borrowed.home_hot()
 RETURNS boolean
 LANGUAGE sql
 STABLE
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
    select exists(select from citrus.agents where name='machome' and state='ready' and running>0
        and seen>now()-interval '60 seconds' and load>1.5*greatest(cpus,1))
$function$;

CREATE OR REPLACE FUNCTION borrowed.expire_slots()
 RETURNS void
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
declare stale uuid;
begin
    for stale in select i.ticket from borrowed.inputs i join citrus.jobs j using(run,check_name)
        where j.agent='macbook' and j.state='claimed' and i.last_beat < now()-interval '120 seconds'
    loop
        perform borrowed.report(stale::text,'return',0);
    end loop;
end $function$;

CREATE OR REPLACE FUNCTION borrowed.report(token text, action text, elapsed real)
 RETURNS boolean
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
declare
    a constant text := 'macbook';
    job record;
    final_fail boolean;
begin
    perform pg_advisory_xact_lock(74658);
    select j.run,j.check_name,r.state,r.repo,'borrowed'=any(j.requires) as declared into job from citrus.jobs j
      join borrowed.inputs i using(run,check_name) join citrus.runs r on r.id=j.run
      where i.ticket=token::uuid and j.agent=a and j.state='claimed'
      for update of j;
    if not found then return false; end if;
    if action='beat' then
        if job.state <> 'open' then return false; end if;
        update citrus.agents set seen=now() where name=a and seen>now()-interval '120 seconds';
        return found;
    end if;
    if job.state <> 'open' then
        update citrus.jobs set state='done',result='cancelled',finished=now()
          where run=job.run and check_name=job.check_name;
    -- A VM job and an Android build (android.sql) may take an hour.
    elsif action in ('pass','fail') and elapsed between 0 and (case when job.check_name in
        ('build-android','android-apk') or exists(select from
        borrowed.inputs vi where vi.ticket=token::uuid and vi.vm) then 3600 else 2400 end) and exists
        (select from citrus.agents where name=a and seen>now()-interval '120 seconds') then
        -- Text checks without a build or network: 26 of 26 MacBook failures were
        -- failures on Home too (13-21.12), so Home does not run them again.
        final_fail:=job.repo like 'local:%' or job.check_name in ('rust.fmt','docs.lint','docs.features')
            -- Citrus's own lint: 9 of 9 finished repeats failed on Home too (to 23.12).
            or (job.check_name='lint' and job.repo like '%/citrus.git')
            -- A label the project declared itself (no hold of ours behind it) stays:
            -- Home was not asked for, so the MacBook's verdict stands (issue 155).
            or (job.declared and not exists(select from borrowed.preference p
                where p.run=job.run and p.check_name=job.check_name));
        if action='fail' then
            insert into borrowed.unreliable(run,check_name,ticket,agent,seconds,retry_on_home)
                values(job.run,job.check_name,token::uuid,a,elapsed,not final_fail)
                on conflict (run,check_name) do nothing;
        end if;
        -- The admission stays until machome passes the same job: a failure
        -- there too is the check's own (trust.sql, revoke_on_home_pass).
        if action='fail' and not final_fail then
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
        -- A return is a lost lease or a busy laptop, not a verdict: the check gets one
        -- more MacBook ticket. After the second return only Home may take it, and a job
        -- only the MacBook can run (lane.offload) ends instead of waiting for nobody.
        update borrowed.offers set capacity_retry=true
          where run=job.run and check_name=job.check_name and not capacity_retry;
        if found then
            delete from borrowed.inputs where run=job.run and check_name=job.check_name;
        else
            update citrus.jobs set state='done',result='cancelled',finished=now()
              where run=job.run and check_name=job.check_name and 'borrowed'=any(requires);
        end if;
        perform pg_notify('citrus_jobs',job.run);
    end if;
    update citrus.agents set running=0,seen=now() where name=a;
    perform pg_notify('citrus_events',job.run);
    return true;
end$function$;

CREATE OR REPLACE FUNCTION borrowed.prefer_native()
 RETURNS void
 LANGUAGE plpgsql
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
declare available integer; ready boolean; hot boolean := borrowed.home_hot();
begin
    perform pg_advisory_xact_lock(74658);
    -- A hot Home leaves a short queue to the MacBook, not only its free slots.
    select true,greatest(0,slots-running)+case when hot then 2*slots else 0 end into ready,available from citrus.agents
    where name='macbook' and state='ready' and seen>now()-interval '20 seconds';
    update citrus.jobs j set requires=p.original from borrowed.preference p
    where j.run=p.run and j.check_name=p.check_name
      and j.requires=array_append(p.original,'borrowed')
        and (p.until_at<=now() or ready is null or (not hot and available=0) or j.state<>'queued'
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
          and (j.resource_class='cargo' or (j.resource_class='heavy' and a.budget>=8))
          and r.priority not in (20,50,1000) and j.outputs='{}' and j.requires <@ a.labels
          and x.label=any(a.labels)
          and not exists(select from borrowed.unreliable u where u.run=j.run and u.check_name=j.check_name)
          and not ('borrowed'=any(j.requires))
           and (j.check_name not like '%.db' or (x.label='postgres-native' and r.image is null))
          and not exists(select from borrowed.inputs i where i.run=j.run and i.check_name=j.check_name)
          and not exists(select from borrowed.preference p where p.run=j.run and p.check_name=j.check_name)
        order by r.priority desc, (j.resource_class='cargo') desc, r.created, j.check_name limit available for update of j skip locked
    ), reserved as (
        insert into borrowed.preference select run,check_name,requires,now()+case when hot then interval '10 minutes' else interval '90 seconds' end
        from picks returning *
    )
    update citrus.jobs j set requires=array_append(j.requires,'borrowed') from reserved p
    where j.run=p.run and j.check_name=p.check_name;
end$function$;

CREATE OR REPLACE FUNCTION borrowed.hold_new_for_macbook()
 RETURNS trigger
 LANGUAGE plpgsql
 SECURITY DEFINER
 SET search_path TO 'pg_catalog', 'pg_temp'
AS $function$
declare free integer; hot boolean := borrowed.home_hot();
begin
    if new.state<>'queued' or coalesce(new.resource_class,'') not in ('cargo','heavy') or new.outputs<>'{}'
       or 'borrowed'=any(new.requires) then
        return null;
    end if;
    select greatest(0,a.slots-a.running)+case when hot then 2*a.slots else 0 end into free from citrus.agents a
     where a.name='macbook' and a.state='ready' and a.seen>now()-interval '20 seconds'
       and new.requires <@ a.labels
       and (new.resource_class='cargo' or a.budget>=8);
    free:=coalesce(free,0)-(select count(*) from borrowed.preference p
        join citrus.jobs j using(run,check_name)
        where j.state='queued' and j.requires=array_append(p.original,'borrowed'));
    if free<=0 then return null; end if;
    if not exists(select from citrus.runs r
        join borrowed.admissions x on x.repo=r.repo and x.check_name=new.check_name
        join citrus.agents a on a.name='macbook' and x.label=any(a.labels)
        where r.id=new.run and r.state='open' and r.priority not in (20,50,1000) and x.label<>'docker'
          and (new.check_name not like '%.db' or (x.label='postgres-native' and r.image is null))
          and (r.image is null or new.check_name not in (
              'pipeline.syntax','backend.db','userbot.db','userbot.release-db','migrations.indexes-db',
              'clyer.db','telenok.server','test','pool','lint','docs','doctor','build')))
       or exists(select from borrowed.unreliable u where u.run=new.run and u.check_name=new.check_name) then
        return null;
    end if;
    insert into borrowed.preference values (new.run,new.check_name,new.requires,now()+case when hot then interval '10 minutes' else interval '150 seconds' end)
    on conflict do nothing;
    update citrus.jobs set requires=array_append(requires,'borrowed')
     where run=new.run and check_name=new.check_name and state='queued';
    return null;
exception when others then
    -- Routing is an optimisation: never fail the run's insert.
    return null;
end$function$;

-- telenok.server lost its admission on 18.12 to three failures of one cause: zray's
-- submodules, which the MacBook cannot fetch. telenok/server has a Cargo.lock of its own that
-- still named that zray commit; the stager now keeps the check on Home while it does.
insert into borrowed.admissions(repo,check_name,label)
    values ('/Users/ianeus/citrus-pool/garvis.git','telenok.server','postgres-native') on conflict do nothing;
delete from borrowed.strikes where repo='/Users/ianeus/citrus-pool/garvis.git' and check_name='telenok.server'
    and at<'2026-12-19';
