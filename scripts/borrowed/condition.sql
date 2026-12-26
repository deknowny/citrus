-- Apply after native.sql. What the broker says of itself once a minute: why it
-- takes no work ("hold battery 35%"), and the busiest processes of the service
-- account. Names, ages and CPU of that account only (lead, 26.12): never the
-- owner's processes, and no arguments, paths or PIDs.
begin;
create table if not exists borrowed.conditions(
    at timestamptz primary key default clock_timestamp(),
    state text not null check(length(state) between 1 and 80),
    processes jsonb not null
);
revoke all on borrowed.conditions from public,citrus_borrowed;
create or replace function borrowed.report_condition(state_in text, processes_in jsonb) returns void
language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare kept jsonb;
begin
    if jsonb_typeof(processes_in)<>'array' or jsonb_array_length(processes_in)>8 then
        raise exception 'invalid processes';
    end if;
    -- Only these three fields are kept, whatever was sent.
    select coalesce(jsonb_agg(jsonb_build_object('name',left(p->>'name',32),
            'age_seconds',(p->>'age_seconds')::bigint,'cpu_percent',(p->>'cpu_percent')::real)),'[]')
        into kept from jsonb_array_elements(processes_in) p;
    insert into borrowed.conditions(state,processes) values(state_in,kept);
    update citrus.agents set resources=coalesce(resources,'{}')||jsonb_build_object('condition',
            jsonb_build_object('at',now(),'state',state_in,'processes',kept))
        where name='macbook' and 'borrowed'=any(labels);
    delete from borrowed.conditions where at<now()-interval '2 days';
end $$;
revoke all on function borrowed.report_condition(text,jsonb) from public;
grant execute on function borrowed.report_condition(text,jsonb) to citrus_borrowed;
commit;
