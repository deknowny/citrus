-- Only on an isolated test pool after native.sql and condition.sql.
begin;
select borrowed.take_slot(8,2,0,false,'test');
do $$
begin
    assert has_function_privilege('citrus_borrowed','borrowed.report_condition(text,jsonb)','execute');
    assert not has_table_privilege('citrus_borrowed','borrowed.conditions','select');
    perform borrowed.report_condition('hold battery 35%',
        '[{"name":"sh","age_seconds":345600,"cpu_percent":100,"arguments":"secret"}]');
    assert (select resources#>>'{condition,state}'='hold battery 35%'
        and resources#>'{condition,processes}'='[{"name":"sh","age_seconds":345600,"cpu_percent":100}]'
        from citrus.agents where name='macbook');
    begin
        perform borrowed.report_condition('eligible cpus=8','{}');
        raise exception 'an object accepted';
    exception when raise_exception then assert sqlerrm='invalid processes';
    end;
    assert (select count(*)=1 and not bool_or(processes::text like '%secret%') from borrowed.conditions);
end $$;
rollback;
