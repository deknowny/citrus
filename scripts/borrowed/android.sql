-- Apply after native.sql alongside brokers with the Android contract (borrowed_android.rs).
-- The MacBook builds the Telenok APK in its persistent tree; Home keeps the APK of
-- each passing build until the run is gone. The integrator's wrapper reads it.
begin;
create table if not exists borrowed.artifacts (
    run text not null,
    check_name text not null check (check_name in ('build-android','android-apk')),
    apk bytea not null check (octet_length(apk) between 23 and 268435456),
    sha256 text not null check (sha256 ~ '^[0-9a-f]{64}$'),
    seconds real not null,
    created timestamptz not null default now(),
    primary key(run,check_name),
    foreign key(run,check_name) references citrus.jobs on delete cascade
);
revoke all on borrowed.artifacts from public,citrus_borrowed;

-- What Home stages beside the snapshot of an `android-apk` run: the garvis commit
-- whose mthell library (built once per commit on Mac Home) goes into the APK, or ''
-- for a build without mthell. The wrapper writes the row before the run is offered.
create table if not exists borrowed.android_inputs (
    run text primary key references citrus.runs(id) on delete cascade,
    garvis text not null check (garvis='' or garvis ~ '^[0-9a-f]{40}$'),
    created timestamptz not null default now()
);
revoke all on borrowed.android_inputs from public,citrus_borrowed;

create or replace function borrowed.finish_artifact(token text, elapsed real, apk bytea)
returns boolean language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare job record;
begin
    perform pg_advisory_xact_lock(74658);
    select j.run,j.check_name into job
    from borrowed.inputs i join borrowed.offers o using(run,check_name)
    join citrus.jobs j using(run,check_name)
    join citrus.runs r on r.id=j.run
    join borrowed.admissions x on x.repo=r.repo and x.check_name=j.check_name and x.label='android'
    where i.ticket=token::uuid and i.worker_slot is not null and o.vm_assets is null
      and r.state='open' and j.state='claimed' and j.agent='macbook'
      and j.check_name in ('build-android','android-apk') and j.outputs='{}'
      and i.last_beat>now()-interval '45 seconds'
    for update of j;
    if not found or elapsed is null or elapsed not between 0 and 3600
       or not exists(select from citrus.agents where name='macbook' and state='ready'
                     and seen>now()-interval '45 seconds') then
        return false;
    end if;
    if apk is null or octet_length(apk) not between 23 and 268435456
       or substring(apk from 1 for 4) <> decode('504b0304','hex') then
        return false;
    end if;
    insert into borrowed.artifacts(run,check_name,apk,sha256,seconds)
        values (job.run,job.check_name,apk,encode(sha256(apk),'hex'),elapsed)
        on conflict (run,check_name) do update set apk=excluded.apk,sha256=excluded.sha256,
            seconds=excluded.seconds,created=now();
    if not borrowed.report_slot(token,'pass',elapsed) then
        raise exception 'Android lease expired before commit';
    end if;
    if not exists (
        select from citrus.jobs where run=job.run and check_name=job.check_name
        and state='done' and result='passed'
    ) then
        raise exception 'Android lease expired before commit';
    end if;
    return true;
end $$;
revoke all on function borrowed.finish_artifact(text,real,bytea) from public;
grant execute on function borrowed.finish_artifact(text,real,bytea) to citrus_borrowed;
commit;
