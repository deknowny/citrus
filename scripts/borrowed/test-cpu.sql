-- Only on an isolated test pool after native.sql and cpu.sql.
begin;
select borrowed.take_slot(8,2,0,false,'test');
do $$
begin
    assert not has_function_privilege('citrus_borrowed','borrowed.record_cpu(real)','execute');
    assert not has_table_privilege('citrus_borrowed','borrowed.cpu_samples','select');
    perform borrowed.record_cpu(25);
    assert (select load=3.5 and resources ? 'cpu_sample_at' from citrus.agents where name='macbook');
    begin
        perform borrowed.record_cpu(101);
        raise exception 'invalid CPU accepted';
    exception when check_violation then null;
    end;
    assert (select count(*)=1 from borrowed.cpu_samples);
end $$;
rollback;
