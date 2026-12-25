"""Every staff session that ended has its record in the bucket. Run every five minutes by AWS Lambda (watch.tf).

It counts the sessions on this server that ended between 10 minutes and a day ago with no sessions/<id> object, and always
reports the number, so silence rings the alarm too.
"""
import datetime as dt
import os


def missing(sessions, has, instance, now):
    """The ids of the sessions that should have a record by now and do not."""
    out = []
    for s in sessions:
        ended = s.get("EndDate")
        if s.get("Target") != instance or not ended or not dt.timedelta(minutes=10) <= now - ended <= dt.timedelta(days=1):
            continue
        if not has(s["SessionId"]):
            out.append(s["SessionId"])
    return out


def handler(event, context):
    import boto3
    ssm, s3 = boto3.client("ssm"), boto3.client("s3")
    bucket, instance = os.environ["BUCKET"], os.environ["INSTANCE"]
    rows = [s for p in ssm.get_paginator("describe_sessions").paginate(State="History", Filters=[{"key": "Target", "value": instance}]) for s in p["Sessions"]]
    has = lambda i: s3.list_objects_v2(Bucket=bucket, Prefix="sessions/" + i, MaxKeys=1).get("KeyCount", 0) > 0
    lost = missing(rows, has, instance, dt.datetime.now(dt.timezone.utc))
    boto3.client("cloudwatch").put_metric_data(Namespace=os.environ["SERVER"] + "/sessions", MetricData=[
        {"MetricName": "SessionsWithoutARecord", "Dimensions": [{"Name": "Server", "Value": os.environ["SERVER"]}], "Value": len(lost)}])
    print("verdict=%s measured=true n_considered=%d missing=%s" % ("session_record_missing" if lost else "session_records_complete", len(rows), lost))
