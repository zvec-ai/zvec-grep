"""Pure measurement policy; raw evidence is retained separately from validity."""
import hashlib
import json
import math
import os

from execution import validate_execution

PHASES = ("embedding",)
POLICY = dict(schema_version=6, cpu_window_seconds=1.0, maximum_sample_gap_seconds=0.25,
              background_threshold_cores=1.0, background_warning_fraction=0.1,
              minimum_batches=100, minimum_warmup_worker_waves=3,
              minimum_p95_samples=100, minimum_p99_samples=1000,
              isolation="fresh process and runtime manager per round",
              input_format="fixed Document template; nominal input size, no tokenizer or output correctness checks",
              input_length_semantics="nominal",
              concurrency="K independent closed-loop callers sharing one resident model",
              execution_diagnostics="optional backend-neutral snapshots; measured counter deltas; runtime peaks include warmup",
              corpus_schedule="deterministic inputs with L whitespace-separated words; closed-loop shared work queue")


def profile(smoke):
    # Evidence metadata, not a runtime switch: production preserves request batches.
    return dict(name="smoke" if smoke else "baseline", duration_seconds=1 if smoke else 15,
                fixed_batch=True,
                maximum_duration_seconds=10 if smoke else 120,
                minimum_batches=3 if smoke else POLICY["minimum_batches"])


def matrix_cases(models, devices, concurrency, lengths, batch_sizes, *, legacy=False):
    """Keep requested v6 shapes exact. Archived v5 matrices used catalog-clamped tiers."""
    if not lengths or not batch_sizes or any(n <= 0 for n in [*lengths,*batch_sizes]):
        raise ValueError("nominal input lengths and batch sizes must be positive")
    cases = []
    for model in models:
        token_limit, batch_limit = model["max_input_tokens"], model["max_batch_size"]
        if (token_limit is not None and token_limit <= 0) or batch_limit <= 0:
            raise ValueError("catalog limits must be positive")
        model_lengths = lengths
        if legacy and token_limit is not None:
            model_lengths = sorted({min(n, token_limit) for n in lengths})
        model_batches = sorted({min(n, batch_limit) for n in batch_sizes}) if legacy else batch_sizes
        for device in devices:
            for length in model_lengths:
                for batch in model_batches:
                    for value in concurrency:
                        case = dict(model=model["model"], device=device, input_tokens=length, batch_size=batch)
                        if legacy:
                            case["budget"] = str(value)
                        else:
                            case["clients"] = value
                        cases.append(case)
    return cases


def unsupported_reason(case, model):
    if model["backend"] == "model2vec" and case["device"] != "cpu":
        return "model2vec supports CPU execution only"
    if "clients" in case and case["batch_size"] > model["max_batch_size"]:
        return f"requested batch exceeds catalog maximum {model['max_batch_size']}"
    return None


def case_path(root, case, round_index=None):
    workload = f'k{case["clients"]}' if "clients" in case else f'c{case["budget"]}'
    path = root/case["model"].split("/",1)[1]/case["device"]/f'l{case["input_tokens"]}'/f'b{case["batch_size"]}'/workload
    return path/f"r{round_index:02d}" if round_index is not None else path


def case_identity(experiment, case, round_index):
    return fingerprint(dict(experiment=experiment,**case,round_index=round_index))


def fingerprint(value):
    return hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()


def experiment_config(args, info, models):
    return dict(policy=POLICY, profile=profile(args.smoke), rounds=args.rounds, seed=args.seed,
                cooldown_seconds=args.cooldown, timeout_seconds=args.timeout,
                clients=args.clients, devices=args.devices, models=models,
                lengths=args.lengths, batch_sizes=args.batch_sizes,
                cases=matrix_cases(models,args.devices,args.clients,args.lengths,args.batch_sizes),
                cache=str(args.cache.resolve()),
                provenance={key: info[key] for key in ("binary_sha256", "source_sha256", "cargo_lock_sha256",
                    "features", "build_profile", "rustc", "build_environment", "ort", "machine")},
                thread_environment={key: os.environ.get(key) for key in
                    ("OMP_NUM_THREADS", "OMP_THREAD_LIMIT", "OMP_DYNAMIC", "OMP_WAIT_POLICY", "KMP_BLOCKTIME",
                     "MKL_NUM_THREADS", "OPENBLAS_NUM_THREADS", "VECLIB_MAXIMUM_THREADS",
                     "RAYON_NUM_THREADS", "TOKENIZERS_PARALLELISM", "CUDA_VISIBLE_DEVICES",
                     "ZVEC_GREP_LLAMA_THREADS_PER_CONTEXT", "ZVEC_GREP_LLAMA_CONTEXT_PARALLELISM",
                     "ZVEC_GREP_EMBEDDING_CONCURRENCY", "ZVEC_GREP_ORT_THREAD_BUDGET")})


def resource_summary(samples, logical_cpus):
    result = {}
    for phase in sorted({s["phase"] for s in samples}):
        values = sorted((s for s in samples if s["phase"] == phase), key=lambda s:s["at_seconds"])
        elapsed = values[-1]["at_seconds"]-values[0]["at_seconds"]
        cpu = values[-1]["cpu_seconds"]-values[0]["cpu_seconds"]
        mean = 100*cpu/elapsed if elapsed > 0 else None
        windows, rejected = [], []
        # Non-overlapping, exact one-second windows. Interpolate cumulative CPU
        # only across adequately sampled endpoints; never bridge a long gap.
        origin = values[0]["at_seconds"]
        edge = origin
        cumulative = values[0]["cpu_seconds"]
        i = 0
        while edge + POLICY["cpu_window_seconds"] <= values[-1]["at_seconds"]:
            target = edge + POLICY["cpu_window_seconds"]
            gaps = []
            while i+1 < len(values) and values[i+1]["at_seconds"] < target:
                gaps.append(values[i+1]["at_seconds"]-values[i]["at_seconds"])
                i += 1
            a, b = values[i], values[i+1]
            span = b["at_seconds"]-a["at_seconds"]
            gaps.append(span)
            next_cpu = a["cpu_seconds"]+(b["cpu_seconds"]-a["cpu_seconds"])*(target-a["at_seconds"])/span
            percent = 100*(next_cpu-cumulative)/POLICY["cpu_window_seconds"]
            if max(gaps) > POLICY["maximum_sample_gap_seconds"] or not 0 <= percent <= logical_cpus*100:
                rejected.append(dict(start_seconds=edge, percent=percent, maximum_gap_seconds=max(gaps)))
            else:
                windows.append(percent)
            edge, cumulative = target, next_cpu
        mean_valid = mean is not None and 0 <= mean <= logical_cpus*100
        footprints = [v["physical_footprint_bytes"] for v in values if v["physical_footprint_bytes"] is not None]
        result[phase] = dict(samples=len(values), sampled_peak_rss_bytes=max(v["rss_bytes"] for v in values),
            last_rss_bytes=values[-1]["rss_bytes"], sampled_peak_physical_footprint_bytes=max(footprints, default=None),
            last_physical_footprint_bytes=values[-1]["physical_footprint_bytes"],
            mean_cpu_cores=mean/100 if mean_valid else None,
            mean_cpu_percent_one_core=mean if mean_valid else None, raw_mean_cpu_percent=mean,
            peak_cpu_percent_one_core=max(windows, default=None) if not rejected else None,
            cpu_peak_window_seconds=POLICY["cpu_window_seconds"], cpu_valid_windows=len(windows),
            cpu_rejected_windows=rejected, cpu_mean_valid=mean_valid)
    return result


def background_summary(intervals, events, started):
    result = {}
    for before, after in zip(events, events[1:]):
        phase = before["phase"]
        if phase not in PHASES:
            continue
        start, end = before["observed_monotonic"]-started, after["observed_monotonic"]-started
        covered = flagged = core_seconds = 0.0
        for sample in intervals:
            overlap = max(0, min(end, sample["end_seconds"])-max(start, sample["start_seconds"]))
            covered += overlap
            core_seconds += overlap*sample["aggregate_cpu_cores"]
            if sample["aggregate_cpu_cores"] > POLICY["background_threshold_cores"]:
                flagged += overlap
        fraction = flagged/covered if covered else None
        result[phase] = dict(duration_seconds=end-start, covered_seconds=covered,
            above_threshold_seconds=flagged, above_threshold_fraction=fraction,
            mean_external_cpu_cores=core_seconds/covered if covered else None,
            warning=fraction is not None and fraction >= POLICY["background_warning_fraction"],
            interpretation="observed external CPU load; impact on measured performance is unproven")
    return result


def validate_accounting(result, requests, input_tokens, batch_size):
    """Recompute measurement statistics; do not inspect model output correctness."""
    if result is None:
        return ["missing benchmark result"]
    errors = []
    if (result.get("schema_version") not in (5, 6) or result.get("input_tokens") != input_tokens
            or result.get("batch_size") != batch_size):
        errors.append("recorded case configuration does not match requested case")
    summary = result.get("embedding", {})
    if not isinstance(summary,dict):
        return errors+["invalid embedding summary"]
    errors.extend(validate_execution(result))
    rows = requests.get("embedding", [])
    if set(requests) != {"embedding"} or not rows:
        return errors+["missing embedding rows or unexpected phases"]
    if result.get("schema_version") == 6:
        k = result.get("clients")
        last_finish = {}
        for row in sorted(rows, key=lambda r:r["issued_ns"]):
            client = row.get("client")
            if type(k) is not int or type(client) is not int or not 0 <= client < k:
                errors.append("embedding: request has invalid client ID")
                break
            if row["issued_ns"] < last_finish.get(client, 0):
                errors.append("embedding: overlapping requests from one client")
                break
            last_finish[client] = row["finished_ns"]
    statuses = [r.get("status") for r in rows]
    if any(s not in ("completed", "timeout", "error") for s in statuses):
        errors.append("embedding: unknown status")
    if sorted(r.get("id",-1) for r in rows) != list(range(len(rows))):
        errors.append("embedding: omitted or duplicated requests")
    expected = dict(scheduled=len(rows),issued=len(rows),completed=statuses.count("completed"),
                    timeout=statuses.count("timeout"),errors=statuses.count("error"))
    if any(summary.get(k) != v for k,v in expected.items()):
        errors.append("embedding: summary/raw accounting mismatch")
    if result.get("protocol_pass") and expected["completed"] != len(rows):
        errors.append("embedding: failed calls marked as a successful round")
    inputs = result.get("provenance",{}).get("inputs",[])
    if not inputs:
        errors.append("embedding: missing input manifest")
    if any(len(r.get("input_indices",[])) != batch_size or
           any(type(i) is not int or not 0 <= i < len(inputs) for i in r.get("input_indices",[])) for r in rows):
        errors.append("embedding: recorded batch inputs do not match configuration")
    if inputs and any(r.get("input_indices") != [(r["id"]*batch_size+i)%len(inputs) for i in range(batch_size)] for r in rows):
        errors.append("embedding: input sequence differs from deterministic corpus schedule")
    # Counts describe what the API returned; zero or B-mismatched counts are not
    # treated as model failures. Only their numeric accounting is checked here.
    if any(type(r.get("vectors")) is not int or r["vectors"] < 0 for r in rows):
        errors.append("embedding: invalid recorded vector count")
    start, finish = summary.get("started_ns"), summary.get("finished_ns")
    if not isinstance(start,int) or not isinstance(finish,int) or finish <= start:
        return errors+["embedding: invalid measurement window"]
    if any(not (start <= r["scheduled_ns"] <= r["issued_ns"] <= r["finished_ns"] <= finish) for r in rows):
        errors.append("embedding: invalid timestamp order")
    if max(r["finished_ns"] for r in rows) != finish:
        errors.append("embedding: measurement does not include final completion")
    elapsed = (finish-start)/1e9
    success = [r for r in rows if r["status"] == "completed"]
    rates = dict(elapsed_seconds=elapsed,
                 vectors_per_second=sum(r["vectors"] for r in success)/elapsed,
                 nominal_tokens_per_second=len(success)*batch_size*input_tokens/elapsed)
    if any(not isinstance(summary.get(k),(float,int)) or
           not math.isclose(summary[k],v,rel_tol=1e-9,abs_tol=1e-9) for k,v in rates.items()):
        errors.append("embedding: incorrect elapsed time or throughput denominator")
    latencies = sorted((r["finished_ns"]-r["issued_ns"])/1e6 for r in success)
    observed = summary.get("call_latency",{})
    if observed.get("n") != len(latencies):
        errors.append("embedding: wrong latency sample count")
    for p,minimum in ((50,1),(95,100),(99,1000)):
        value = latencies[math.ceil(len(latencies)*p/100)-1] if len(latencies)>=minimum else None
        actual = observed.get(f"p{p}_ms")
        if (value is None and actual is not None) or (value is not None and
                (not isinstance(actual,(float,int)) or not math.isclose(actual,value,rel_tol=1e-9,abs_tol=1e-9))):
            errors.append(f"embedding: incorrect p{p} latency or sample threshold")
    return errors


def checked_accounting(result,requests,input_tokens,batch_size):
    try:
        return validate_accounting(result,requests,input_tokens,batch_size)
    except (KeyError,TypeError,ValueError,AttributeError) as error:
        return [f"malformed benchmark evidence: {type(error).__name__}: {error}"]
