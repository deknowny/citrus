-- Install after native.sql and runtime-channel.sql. No raw log strings.
begin;
create table if not exists borrowed.runtime_diagnostics (
    at timestamptz not null default clock_timestamp(),
    generation bigint not null references borrowed.runtime_releases on delete cascade,
    stage text not null,
    code text not null,
    primary key(generation,stage,code,at)
);
create table if not exists borrowed.job_diagnostics (
    at timestamptz not null default clock_timestamp(),
    run text not null,
    check_name text not null,
    stage text not null,
    code text not null,
    primary key(run,check_name,stage,code,at),
    foreign key(run,check_name) references citrus.jobs on delete cascade
);
revoke all on borrowed.runtime_diagnostics,borrowed.job_diagnostics from public,citrus_borrowed;

create or replace function borrowed.runtime_diagnostic(g bigint, phase text, reason text)
returns void language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
begin
    if phase is null or reason is null or not ((phase='download' and reason in ('started','verified','failed'))
         or (phase='stage' and reason in ('verified','failed'))
         or (phase='launch' and reason in ('started','failed'))
         or (phase='readiness' and reason in ('ready','preempted','timeout','limactl-exit',
             'vz-error','ssh-error','guest-provision-error','socket-error','permission-denied'))
         or (phase='activate' and reason in ('ready','failed'))) then
        return;
    end if;
    perform pg_advisory_xact_lock(74659);
    insert into borrowed.runtime_diagnostics(generation,stage,code)
    select h.generation,phase,reason from borrowed.runtime_head h where h.generation=g
      and not exists(select from borrowed.runtime_diagnostics d where d.generation=g
        and d.stage=phase and d.code=reason and d.at>now()-interval '30 seconds');
end $$;

create or replace function borrowed.job_diagnostic(token text, phase text, reason text)
returns void language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
begin
    if phase is null or reason is null or not ((phase='prepare' and reason in ('input-error','local-io','database-error'))
         or (phase='executor' and reason in ('pass','fail','return'))) then
        return;
    end if;
    perform pg_advisory_xact_lock(74659);
    insert into borrowed.job_diagnostics(run,check_name,stage,code)
    select j.run,j.check_name,phase,reason
    from borrowed.inputs i join citrus.jobs j using(run,check_name)
    join citrus.runs r on r.id=j.run
    where i.ticket::text=token and j.agent='macbook' and j.state='claimed'
      and r.state='open' and i.last_beat>now()-interval '45 seconds'
      and not exists(select from borrowed.job_diagnostics d where d.run=j.run
        and d.check_name=j.check_name and d.stage=phase and d.code=reason
        and d.at>now()-interval '30 seconds');
end $$;

revoke all on function borrowed.runtime_diagnostic(bigint,text,text),
    borrowed.job_diagnostic(text,text,text) from public;
grant execute on function borrowed.runtime_diagnostic(bigint,text,text),
    borrowed.job_diagnostic(text,text,text) to citrus_borrowed;
commit;
