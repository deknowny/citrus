-- Only the authenticated Home registrar can record CPU samples. Store
-- one normalized percentage, never process names, arguments or PIDs.
begin;
create table if not exists borrowed.cpu_samples(
    at timestamptz primary key default clock_timestamp(),
    percent real not null check(percent between 0 and 100)
);
revoke all on borrowed.cpu_samples from public,citrus_borrowed;
create or replace function borrowed.record_cpu(p real) returns void
language plpgsql set search_path=pg_catalog,pg_temp as $$
begin
    insert into borrowed.cpu_samples(percent) values(p);
    update citrus.agents set load=cpus*p/100.0,
        resources=coalesce(resources,'{}')||jsonb_build_object('cpu_sample_at',now())
        where name='macbook' and 'borrowed'=any(labels);
    delete from borrowed.cpu_samples where at<now()-interval '2 days';
end $$;
revoke all on function borrowed.record_cpu(real) from public,citrus_borrowed;
commit;
