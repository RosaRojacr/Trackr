"""Transport/security contracts that must hold without a running Rust service."""

from contextlib import asynccontextmanager
import unittest
import json

import httpx

from trackr_fastapi.app import backend_origin, create_app, listen_address


class Bytes(httpx.AsyncByteStream):
    def __init__(self, content):
        self.content = content

    async def __aiter__(self):
        yield self.content


def upstream_response(status, content, headers=None):
    return httpx.Response(status, stream=Bytes(content), headers=headers)


@asynccontextmanager
async def adapter(handler):
    app = create_app("http://127.0.0.1:18002", transport=httpx.MockTransport(handler))
    async with app.router.lifespan_context(app):
        async with httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app), base_url="http://127.0.0.1:18004",
        ) as client:
            yield client


class AdapterTests(unittest.IsolatedAsyncioTestCase):
    async def test_served_openapi_retains_typed_rust_contracts(self):
        async def backend(request):
            self.fail("documentation must not require a running backend")

        async with adapter(backend) as client:
            response = await client.get("/openapi.json")
            self.assertEqual(response.status_code, 200)
            document = response.json()
            operation = document["paths"]["/api/tasks"]["post"]
            request_schema = operation["requestBody"]["content"]["application/json"]["schema"]
            task_schema = document
            for part in request_schema["$ref"].removeprefix("#/").split("/"):
                task_schema = task_schema[part]
            self.assertEqual(task_schema["properties"]["title"]["type"], "string")
            self.assertIn("title", task_schema["required"])
            self.assertIn("201", operation["responses"])
            self.assertIn("/api/connection-decisions/{id}/control", document["paths"])
            self.assertFalse(any(path.startswith("/api/workflow") for path in document["paths"]))
            self.assertEqual((await client.get("/api/workflows")).status_code, 404)
            project = document["paths"]["/api/projects/{id}"]
            self.assertIn("patch", project)
            self.assertIn("delete", project)
            rename_ref = project["patch"]["requestBody"]["content"]["application/json"]["schema"]
            rename_schema = document
            for part in rename_ref["$ref"].removeprefix("#/").split("/"):
                rename_schema = rename_schema[part]
            self.assertTrue(
                {"name", "expected_binding_revision", "operation_id"}
                <= set(rename_schema["required"])
            )
            goals = document["paths"]["/api/projects/{project_id}/goals"]
            project_id, = goals["parameters"]
            self.assertEqual((project_id["name"], project_id["in"], project_id["required"]),
                             ("project_id", "path", True))
            schemas = document["components"]["schemas"]
            request_ref = goals["put"]["requestBody"]["content"]["application/json"]["schema"]["$ref"]
            update = schemas[request_ref.rsplit("/", 1)[1]]
            self.assertEqual(set(update["required"]), {"goals", "expected_revision"})
            self.assertEqual(update["properties"]["goals"]["maxLength"], 10_000)
            self.assertFalse(update["additionalProperties"])
            for method in ["get", "put"]:
                ref = goals[method]["responses"]["200"]["content"]["application/json"]["schema"]["$ref"]
                self.assertEqual(set(schemas[ref.rsplit("/", 1)[1]]["required"]), {"goals", "revision"})
            self.assertIn("409", goals["put"]["responses"])
            review = document["paths"]["/api/projects/{project_id}/goals/review"]
            self.assertEqual(review["parameters"], goals["parameters"])
            ref = review["get"]["responses"]["200"]["content"]["application/json"]["schema"]["$ref"]
            fields = schemas[ref.rsplit("/", 1)[1]]["properties"]
            self.assertEqual(set(fields), {"revision", "decision_required", "reason"})
            self.assertEqual(fields["revision"]["type"], "integer")
            self.assertEqual(fields["decision_required"]["type"], "boolean")
            self.assertEqual(set(fields["reason"]["type"]), {"string", "null"})
            check_path = "/api/projects/{project_id}/completion-check"
            check = document["paths"][check_path]
            candidate = document["paths"][check_path + "/candidate"]
            self.assertEqual(set(check), {"get", "head", "parameters"})
            self.assertEqual(set(candidate), {"put", "parameters"})
            self.assertEqual(check["parameters"], goals["parameters"])
            self.assertEqual(candidate["parameters"], goals["parameters"])
            put = candidate["put"]
            ref = put["requestBody"]["content"]["application/json"]["schema"]["$ref"]
            submission = schemas[ref.rsplit("/", 1)[1]]
            self.assertEqual(set(submission["required"]), {
                "expected_goals_revision", "expected_candidate_sha256", "candidate_sha256",
            })
            self.assertEqual(set(submission["properties"]), set(submission["required"]))
            self.assertFalse(submission["additionalProperties"])
            expected = submission["properties"]["expected_candidate_sha256"]
            self.assertEqual(set(expected["type"]), {"string", "null"})
            self.assertEqual(submission["properties"]["candidate_sha256"]["type"], "string")
            for digest_field in ("candidate_sha256", "expected_candidate_sha256"):
                self.assertEqual(submission["properties"][digest_field]["pattern"], "^[0-9a-f]{64}$")
            self.assertIn("409", put["responses"])
            state = check["get"]["responses"]["200"]["content"]["application/json"]["schema"]
            self.assertEqual(put["responses"]["200"]["content"]["application/json"]["schema"], state)
            fields = {"project_id", "goals_revision", "checker_id", "criteria",
                      "candidate_sha256", "status", "findings"}
            result = schemas[state["$ref"].rsplit("/", 1)[1]]
            self.assertEqual(set(result["required"]), fields)
            self.assertEqual(set(result["properties"]), fields)
            for name in ("checker_id", "criteria", "candidate_sha256", "findings"):
                self.assertEqual(set(result["properties"][name]["type"]), {"string", "null"})
            status = result["properties"]["status"]
            if "$ref" in status:
                status = schemas[status["$ref"].rsplit("/", 1)[1]]
            self.assertEqual(set(status["enum"]), {
                "unconfigured", "awaiting_candidate", "pending", "passed", "failed", "inconclusive", "stale",
            })
            orchestrate = document["paths"]["/api/task-lists"]["post"]
            ref = orchestrate["requestBody"]["content"]["application/json"]["schema"]["$ref"]
            task_list = schemas[ref.rsplit("/", 1)[1]]
            self.assertEqual(set(task_list["required"]), {"goals", "expected_goals_revision", "model"})
            self.assertEqual(task_list["properties"]["goals"]["maxLength"], 10_000)
            self.assertEqual(task_list["properties"]["expected_goals_revision"]["type"], "integer")
            self.assertFalse({"title", "description"} & task_list["properties"].keys())
            self.assertFalse(task_list["additionalProperties"])
            self.assertIn("201", orchestrate["responses"])
            self.assertIn("409", orchestrate["responses"])
            self.assertNotIn("/api/projects/{id}/binding", document["paths"])
            self.assertNotIn("/api/projects/{id}/reconnect", document["paths"])
            changes = document["paths"]["/api/project-changes"]
            after = next(parameter for parameter in changes["parameters"] if parameter["name"] == "after")
            self.assertFalse(after["required"])
            self.assertEqual(after["schema"]["format"], "uuid")
            self.assertIn("/api/projects/{id}/reconcile", document["paths"])
            create = document["paths"]["/api/projects"]["post"]
            source, = create["parameters"]
            self.assertEqual((source["in"], source["name"], source["required"]), ("query", "native_source", False))
            self.assertEqual(document["components"]["schemas"][source["schema"]["$ref"].split("/")[-1]]["enum"],
                             ["legacy", "private_editor"])
            self.assertNotIn("parameters", document["paths"]["/api/projects"]["get"])
            lookup = document["paths"]["/api/project-native-source"]
            self.assertEqual([(p["name"], p["required"]) for p in lookup["parameters"]], [("project_id", True)])
            capability = document["components"]["schemas"]["Response_ProjectNativeSource"]
            self.assertEqual(set(capability["required"]), {"source", "editor", "private_creation_enabled"})
            self.assertNotIn("/api/hierarchy/workspaces", document["paths"])
            self.assertNotIn("space_id", task_schema["properties"])
            self.assertNotIn("space_name", task_schema["properties"])
            parallelism = document["paths"]["/api/projects/{id}/parallelism"]["put"]
            control_ref = parallelism["requestBody"]["content"]["application/json"]["schema"]
            control = document
            for part in control_ref["$ref"].removeprefix("#/").split("/"):
                control = control[part]
            self.assertIn("max_parallel_tasks", control["required"])
            self.assertEqual(control["properties"]["max_parallel_tasks"]["minimum"], 1)
            self.assertEqual(control["properties"]["max_parallel_tasks"]["maximum"], 16)
            queue_schema = document["components"]["schemas"]["Response_QueueState"]
            self.assertIn("active_task_ids", queue_schema["required"])
            self.assertEqual(queue_schema["properties"]["active_task_ids"]["type"], "array")
            self.assertNotIn("active_task_id", queue_schema["properties"])
            focus = document["paths"]["/api/hierarchy/agents/{id}/focus"]
            focus_params = {p["name"]: p for p in focus["parameters"]}
            self.assertTrue(focus_params["project_id"]["required"])
            self.assertNotIn("format", focus_params["id"]["schema"])  # opaque Herdr pane, not UUID
            focus_ref = focus["post"]["requestBody"]["content"]["application/json"]["schema"]["$ref"]
            focus_schema = document["components"]["schemas"][focus_ref.rsplit("/", 1)[1]]
            self.assertEqual(set(focus_schema["required"]), {"workspace_id", "tab_id", "expected_name", "expected_occupancy_id"})
            self.assertEqual(focus_schema["properties"]["expected_occupancy_id"]["format"], "uuid")
            hierarchy = document["components"]["schemas"]["Response_HerdrHierarchy"]
            self.assertIn("focused_agent_id", hierarchy["required"])
            self.assertEqual(set(hierarchy["properties"]["focused_agent_id"]["type"]), {"string", "null"})
            cleanup = document["paths"]["/api/tasks/completed"]
            self.assertTrue(next(p for p in cleanup["parameters"] if p["name"] == "project_id")["required"])
            self.assertNotIn("requestBody", cleanup["delete"])

    async def test_completion_check_preserves_null_omission_and_rust_status(self):
        path = "/api/projects/00000000-0000-4000-8000-000000000001/completion-check"
        submit = path + "/candidate"
        digest = b"d" * 64
        missing = b'{"expected_goals_revision":3,"candidate_sha256":"' + digest + b'"}'
        explicit = missing[:-1] + b',"expected_candidate_sha256":null}'
        stale = b'{"detail":{"code":"project_conflict","message":"Candidate changed"}}'
        invalid = b'{"detail":"missing field `expected_candidate_sha256`"}'
        state = b'{"project_id":"00000000-0000-4000-8000-000000000001","goals_revision":3,' \
                b'"checker_id":"external","criteria":"acceptance","candidate_sha256":null,' \
                b'"status":"awaiting_candidate","findings":null}'
        calls = []
        replies = iter([(200, state), (422, invalid), (409, stale)])

        async def backend(request):
            calls.append((request.method, request.url.raw_path, await request.aread()))
            status, body = next(replies)
            return upstream_response(status, body, {"content-type": "application/json"})

        async with adapter(backend) as client:
            self.assertEqual((await client.get(path)).content, state)
            for payload, expected in [(missing, (422, invalid)), (explicit, (409, stale))]:
                reply = await client.put(submit, content=payload, headers={"content-type": "application/json"})
                self.assertEqual((reply.status_code, reply.content), expected)
            self.assertEqual((await client.put(path, json={"status": "passed"})).status_code, 405)
        self.assertEqual(calls, [("GET", path.encode(), b""), ("PUT", submit.encode(), missing),
                                 ("PUT", submit.encode(), explicit)])

    async def test_goals_preserve_plain_text_and_stale_revision_response(self):
        path = "/api/projects/00000000-0000-4000-8000-000000000001/goals"
        update = b'{"goals":"  first\\nsecond\\r\\n","expected_revision":0}'
        current = b'{"goals":"other\\nwriter","revision":1}'
        stale = b'{"detail":{"code":"project_conflict","message":"Workspace goals changed"}}'
        seen = []

        async def backend(request):
            seen.append((request.method, request.url.path, await request.aread()))
            status, body = (200, current) if request.method == "GET" else (409, stale)
            return upstream_response(status, body, {"content-type": "application/json"})

        async with adapter(backend) as client:
            self.assertEqual((await client.get(path)).content, current)
            rejected = await client.put(path, content=update, headers={"content-type": "application/json"})
            self.assertEqual((rejected.status_code, rejected.content), (409, stale))
        self.assertEqual(seen, [("GET", path, b""), ("PUT", path, update)])

    async def test_goal_decision_forwards_project_and_original_revision(self):
        path = "/api/projects/00000000-0000-4000-8000-000000000001/goals"
        pending = b'{"revision":7,"decision_required":true,"reason":"Not related to this workspace"}'
        cleared = b'{"goals":"","revision":8}'
        conflict = b'{"detail":"Workspace goals changed"}'
        rewrite = b'{"goals":"Retest the parser\\nKeep offline mode working.","expected_revision":7}'
        auto_fill = b'{"goals":"","expected_revision":7}'
        calls = []
        replies = iter([(200, pending), (200, cleared), (409, conflict)])

        async def backend(request):
            calls.append((request.method, request.url.raw_path, await request.aread()))
            status, body = next(replies)
            return upstream_response(status, body, {"content-type": "application/json"})

        async with adapter(backend) as client:
            self.assertEqual((await client.get(path + "/review")).content, pending)
            for choice, expected in [(auto_fill, (200, cleared)), (rewrite, (409, conflict))]:
                response = await client.put(path, content=choice, headers={"content-type": "application/json"})
                self.assertEqual((response.status_code, response.content), expected)
        self.assertEqual(calls, [
            ("GET", (path + "/review").encode(), b""),
            ("PUT", path.encode(), auto_fill),
            ("PUT", path.encode(), rewrite),
        ])

    async def test_orchestrate_forwards_verbatim_goals_and_admission_conflict(self):
        path = "/api/task-lists?project_id=00000000-0000-4000-8000-000000000001"
        prefix = "  Keep offline mode working.\r\n"
        goals = prefix + "\U0001D11E" * (10_000 - len(prefix))  # One scalar, four UTF-8 bytes each.
        payload = json.dumps({"goals": goals, "expected_goals_revision": 11, "model": "provider/model",
                              "task_type_preferences": {"ask_user": 1}}, ensure_ascii=False).encode()
        conflict = b'{"detail":"Workspace goals changed"}'
        calls = []

        async def backend(request):
            calls.append((request.method, request.url.raw_path, await request.aread()))
            return upstream_response(409, conflict, {"content-type": "application/json"})

        async with adapter(backend) as client:
            response = await client.post(path, content=payload, headers={"content-type": "application/json"})
            self.assertEqual((response.status_code, response.content), (409, conflict))
        self.assertEqual(calls, [("POST", path.encode(), payload)])

    async def test_native_source_preserves_exact_selector_and_rejection(self):
        project = "00000000-0000-4000-8000-000000000001"
        create_body = b'{"operation_id":"00000000-0000-4000-8000-000000000002","name":null}'
        rejected = b'{"detail":"private source unavailable"}'
        info = b'{"source":"legacy","editor":"not_instrumented","private_creation_enabled":true}'
        requests = []

        async def backend(request):
            requests.append((request.method, request.url.raw_path, await request.aread()))
            code, data = (409, rejected) if request.method == "POST" else (200, info)
            return upstream_response(code, data, {"content-type": "application/json"})

        read = f"/api/project-native-source?project_id={project}"
        async with adapter(backend) as client:
            for suffix in ["", "?native_source=legacy", "?native_source=private_editor"]:
                reply = await client.post("/api/projects" + suffix, content=create_body,
                                          headers={"content-type": "application/json"})
                self.assertEqual((reply.status_code, reply.content), (409, rejected))
            self.assertEqual((await client.get(read)).content, info)
        self.assertEqual(requests, [
            ("POST", b"/api/projects", create_body),
            ("POST", b"/api/projects?native_source=legacy", create_body),
            ("POST", b"/api/projects?native_source=private_editor", create_body),
            ("GET", read.encode(), b""),
        ])

    async def test_complete_and_streamed_asgi_bodies_keep_rejection_and_bytes(self):
        seen = []

        async def backend(request):
            seen.append((request.headers.get("transfer-encoding"), await request.aread()))
            return upstream_response(409, b"scope refused")

        app = create_app("http://127.0.0.1:18002", transport=httpx.MockTransport(backend))
        body = b'{"name":null}'
        for parts, encoding in [([body], None), ([b"", body[:4], body[4:]], "chunked")]:
            # Uvicorn may deliver an entire POST in one ASGI event; ASGITransport
            # itself always supplies a separate empty terminal event.
            messages = iter({"type": "http.request", "body": part, "more_body": i + 1 < len(parts)}
                            for i, part in enumerate(parts))

            async def framed(scope, receive, send):
                async def next_frame():
                    event = next(messages, None)
                    return event if event is not None else await receive()
                await app(scope, next_frame, send)

            async with app.router.lifespan_context(app), httpx.AsyncClient(
                transport=httpx.ASGITransport(app=framed), base_url="http://127.0.0.1:18004",
            ) as client:
                result = await client.post("/api/projects?native_source=invalid", json={"name": None})
                self.assertEqual((result.status_code, result.content), (409, b"scope refused"))
                self.assertEqual(seen.pop(), (encoding, body))

    async def test_goal_attempts_forward_scoped_read_only_history(self):
        task = "00000000-0000-4000-8000-000000000001"
        project = "00000000-0000-4000-8000-000000000002"
        path = f"/api/tasks/{task}/goal-attempts?project_id={project}"
        history = {"attempts": [{
            "attempt_id": "00000000-0000-4000-8000-000000000003",
            "execution_succeeded": True, "execution_error": None,
            "report": {"outcome": "partial", "reason": "One file remains", "evidence": "2 of 3 files", "replay_safe": True},
            "disposition": "retry_scheduled",
        }, {
            "attempt_id": "00000000-0000-4000-8000-000000000007",
            "execution_succeeded": True, "execution_error": None,
            "report": {"outcome": "partial", "reason": "One file remains", "evidence": "2 of 3 files", "replay_safe": True},
            "disposition": "repair_scheduled",
        }, {
            "attempt_id": "00000000-0000-4000-8000-000000000008",
            "execution_succeeded": True, "execution_error": None,
            "report": {"outcome": "partial", "reason": "Input changed", "evidence": "Required source no longer complete", "replay_safe": True},
            "disposition": "prerequisite_wait",
            "wait_prerequisite_ids": ["00000000-0000-4000-8000-000000000009"],
        }, {
            "attempt_id": "00000000-0000-4000-8000-000000000010",
            "parent_attempt_id": "00000000-0000-4000-8000-000000000007",
            "execution_succeeded": False, "execution_error": "provider disconnected",
            "report": None, "checkpoint": "unknown_dispatch", "diagnostic_readback": None,
            "disposition": "diagnostic_scheduled",
        }], "recoveries": [{
            "attempt_id": "00000000-0000-4000-8000-000000000004",
            "run_id": "00000000-0000-4000-8000-000000000005",
            "runtime_id": "00000000-0000-4000-8000-000000000006",
            "first_ms": 1, "last_ms": 1200001, "deadline_ms": 1200001, "elapsed_ms": 1200000,
            "first_failure": "Active command, idle worker", "observation": "stop_unconfirmed",
            "detail": "Stop response missing", "cleanup_phase": None, "progress": "No new actions",
            "play_generation": 1, "retry_spent": False, "escalated_ms": 1200001,
            "resolved_ms": None, "disposition": None, "stop_state": "unconfirmed",
            "recent_actions": ["started", "tool_finished"], "capabilities": ["read_receipt"],
            "next_readback": "Read exact terminal receipt",
        }]}
        seen = []

        async def backend(request):
            seen.append((request.method, request.url.raw_path.decode(), await request.aread()))
            return upstream_response(200, json.dumps(history).encode(), {"content-type": "application/json"})

        async with adapter(backend) as client:
            document = (await client.get("/openapi.json")).json()
            summary = document["paths"]["/api/tasks/{id}/goal-attempts"]["get"]["summary"]
            for disposition in ("diagnostic_scheduled", "repair_scheduled", "prerequisite_wait"):
                self.assertIn(disposition, summary)
            attempt = document["components"]["schemas"]["Response_GoalAttempt"]
            self.assertEqual(set(attempt["required"]), {"attempt_id", "execution_succeeded", "execution_error",
                                                       "report", "disposition", "parent_attempt_id",
                                                       "checkpoint", "diagnostic_readback"})
            self.assertIn({"type": "null"}, attempt["properties"]["report"]["anyOf"])
            self.assertEqual(set(attempt["properties"]["execution_error"]["type"]), {"null", "string"})
            ids = attempt["properties"]["wait_prerequisite_ids"]
            self.assertEqual((ids["type"], ids["items"]["format"]), ("array", "uuid"))
            recovery = document["components"]["schemas"]["Response_WorkerRecovery"]["properties"]
            self.assertTrue(set(history["recoveries"][0]) <= set(recovery))
            self.assertEqual(recovery["recent_actions"]["type"], "array")
            self.assertEqual(recovery["elapsed_ms"]["type"], "integer")
            response = await client.get(path)
            self.assertEqual(response.status_code, 200)
            self.assertEqual(response.json(), history)
            self.assertEqual((await client.post(path, json={})).status_code, 405)
        self.assertEqual(seen, [("GET", path, b"")])

    async def test_native_observation_schema_keeps_nullable_evidence_required(self):
        async def backend(request):
            self.fail("schema inspection must not contact the backend")

        async with adapter(backend) as client:
            document = (await client.get("/openapi.json")).json()
        source = document["components"]["schemas"]["Response_NativeTaskSource"]
        self.assertTrue({"steering", "parent_prompt_id", "todo"} <= set(source["required"]))
        self.assertEqual(source["properties"]["steering"]["type"], "boolean")
        # These fields are always serialized, but absent ancestry/list evidence
        # is JSON null, not an omitted property or fabricated string/object.
        self.assertEqual(
            set(source["properties"]["parent_prompt_id"]["type"]), {"string", "null"}
        )
        self.assertIn({"type": "null"}, source["properties"]["todo"].get("anyOf", []))

    async def test_raw_bodies_backend_errors_and_origin_rewrite(self):
        bodies = [b'{"title":"item"}', b'{"title":"item","model":null}', b'{"title":']
        seen = []
        error = b'{"detail":{"code":"backend_validation","extra":null}}'

        async def backend(request):
            seen.append((await request.aread(), request.headers, request.url))
            return upstream_response(422, error, {"content-type": "application/json"})

        async with adapter(backend) as client:
            for body in bodies:
                response = await client.post(
                    "/api/tasks?opaque=%2F%3F&x=1&x=2", content=body,
                    headers={"content-type": "application/json", "origin": "http://127.0.0.1:18004"},
                )
                self.assertEqual((response.status_code, response.content), (422, error))
                self.assertEqual(response.headers["cache-control"], "no-store")
        self.assertEqual([body for body, _, _ in seen], bodies)
        for _, headers, url in seen:
            self.assertEqual(headers["origin"], "http://127.0.0.1:18002")
            self.assertEqual(headers["host"], "127.0.0.1:18002")
            self.assertEqual(url.query, b"opaque=%2F%3F&x=1&x=2")

    async def test_todo_guards_and_delete_body_are_forwarded_without_coercion(self):
        project = "00000000-0000-4000-8000-000000000001"
        source = "00000000-0000-4000-8000-000000000002"
        operation = "00000000-0000-4000-8000-000000000003"
        binding = f"/api/projects/{project}/todo-bindings"
        transitions = f"/api/projects/{project}/todo-lists/{source}/transitions"
        requests = [
            ("POST", binding, json.dumps({
                "source_id": source, "expected_source_sequence": 9,
                "expected_workspace_revision": 4, "expected_revision": None,
                "capability": "observe", "operation_id": operation,
            }).encode()),
            ("POST", transitions, json.dumps({
                "operation_id": operation, "expected_revision": "opaque:/revision",
                "expected_source_instance_id": source, "expected_branch_id": "branch:1",
                "expected_generation_id": None,
                "operation": {"op": "block", "task": "task", "reason": "A\nB"},
            }).encode()),
            ("DELETE", f"{binding}/{source}", json.dumps({
                "expected_revision": 5, "operation_id": operation,
            }).encode()),
        ]
        seen = []
        rejection = b'{"detail":{"code":"todo_revision_conflict","current_revision":"native:2","retryable":false}}'

        async def backend(request):
            seen.append((request.method, request.url.path, await request.aread()))
            return upstream_response(409, rejection, {"content-type": "application/json"})

        async with adapter(backend) as client:
            for method, path, body in requests:
                response = await client.request(method, path, content=body, headers={
                    "content-type": "application/json", "origin": "http://127.0.0.1:18004",
                })
                self.assertEqual((response.status_code, response.content), (409, rejection))
        self.assertEqual(seen, requests)

    async def test_focus_conflicts_and_scoped_cleanup_keep_rust_results(self):
        project = "00000000-0000-4000-8000-000000000001"
        query = f"project_id={project}"
        guards = b'{"workspace_id":"w1","tab_id":"w1:t2","expected_name":"same name","expected_occupancy_id":"00000000-0000-4000-8000-000000000002"}'
        conflict = b'{"detail":"pane has been replaced; refresh"}'
        empty = b'{"deleted_ids":[]}'
        calls = []

        async def backend(request):
            calls.append((request.method, request.url.raw_path, await request.aread()))
            code, body = (409, conflict) if request.method == "POST" else (200, empty)
            return upstream_response(code, body, {"content-type": "application/json"})

        focus = f"/api/hierarchy/agents/w1%3Ap2/focus?{query}"
        cleanup = f"/api/tasks/completed?{query}"
        async with adapter(backend) as client:
            rejected = await client.post(focus, content=guards, headers={"content-type": "application/json"})
            self.assertEqual((rejected.status_code, rejected.content), (409, conflict))
            no_op = await client.delete(cleanup)
            self.assertEqual((no_op.status_code, no_op.content), (200, empty))
        self.assertEqual(calls, [
            ("POST", focus.encode(), guards), ("DELETE", cleanup.encode(), b""),
        ])

    async def test_todo_snapshot_and_history_survive_adapter_without_filtering(self):
        project = "00000000-0000-4000-8000-000000000001"
        list_id = "00000000-0000-4000-8000-000000000002"
        snapshot = {
            "present": True, "phases": [
                {"title": "empty", "closed": 0, "completed": 0, "abandoned": 0, "total": 0, "items": []},
                {"title": "phase\nwith full title", "closed": 2, "completed": 1, "abandoned": 1, "total": 5,
                 "items": [{"content": f"full\n{status}", "status": status,
                            "blocker": "external condition" if status == "blocked" else None}
                           for status in ("pending", "in_progress", "completed", "abandoned", "blocked")]},
            ],
        }
        payload = json.dumps({"events": [{"id": 101, "projection": snapshot}], "next_cursor": 101}).encode()
        seen = []

        async def backend(request):
            seen.append(request.url.query)
            return upstream_response(200, payload, {"content-type": "application/json"})

        async with adapter(backend) as client:
            response = await client.get(
                f"/api/projects/{project}/todo-lists/{list_id}/history?limit=100&cursor=99",
            )
            self.assertEqual(response.status_code, 200)
            self.assertEqual(response.content, payload)
        self.assertEqual(seen, [b"limit=100&cursor=99"])

    async def test_browser_boundary_rejects_before_forwarding(self):
        async def backend(request):
            self.fail("rejected browser request reached backend")

        async with adapter(backend) as client:
            cases = [
                ({"host": "evil.example", "content-type": "application/json"}, 400),
                ({"origin": "http://evil.example", "content-type": "application/json"}, 403),
                ({"origin": "null", "content-type": "application/json"}, 403),
                ({"origin": "http://127.0.0.1:18002", "content-type": "application/json"}, 403),
                ({"origin": "http://127.0.0.1:18004", "content-type": "text/plain"}, 415),
            ]
            for headers, expected in cases:
                with self.subTest(headers=headers):
                    response = await client.post("/api/tasks", content=b"{}", headers=headers)
                    self.assertEqual(response.status_code, expected)
                    self.assertEqual(response.headers["cache-control"], "no-store")
                    self.assertNotIn("access-control-allow-origin", response.headers)
            response = await client.options("/api/tasks", headers={
                "origin": "https://evil.example", "access-control-request-method": "POST",
            })
            self.assertNotIn("access-control-allow-origin", response.headers)

    async def test_delete_needs_no_json_and_secrets_are_never_replayed(self):
        seen = []

        async def backend(request):
            seen.append(request.headers)
            return upstream_response(204, b"", {"set-cookie": "backend_secret=hidden", "access-control-allow-origin": "*"})

        async with adapter(backend) as client:
            for _ in range(2):
                response = await client.delete("/api/tasks/not-a-uuid", headers={
                    "authorization": "Bearer hidden", "cookie": "browser_secret=hidden",
                    "proxy-authorization": "Basic hidden", "x-forwarded-host": "evil.example",
                    "forwarded": "host=evil.example", "origin": "http://127.0.0.1:18004",
                })
                self.assertEqual(response.status_code, 204)
                self.assertEqual(response.content, b"")
                self.assertNotIn("set-cookie", response.headers)
                self.assertNotIn("access-control-allow-origin", response.headers)
        for headers in seen:
            for name in ("authorization", "cookie", "proxy-authorization", "x-forwarded-host", "forwarded"):
                self.assertNotIn(name, headers)

    async def test_proxy_and_static_traversal_targets_cannot_reach_backend(self):
        async def backend(request):
            self.fail("unsafe target reached backend")

        async with adapter(backend) as client:
            for path in (
                "/http://evil.example/api/tasks", "/api/unrecognized",
                "/static/%2e%2e/private", "/static/%2f%2fevil.example/file", "/static/%5cprivate",
            ):
                with self.subTest(path=path):
                    response = await client.get(path)
                    self.assertIn(response.status_code, (400, 404))

    async def test_transport_failure_is_generic_and_never_retried(self):
        for exception, status in ((httpx.ConnectError, 502), (httpx.ReadTimeout, 504)):
            calls = []

            async def backend(request):
                calls.append(request)
                raise exception("secret internal network details", request=request)

            async with adapter(backend) as client:
                response = await client.post("/api/tasks", content=b"{}", headers={"content-type": "application/json"})
                self.assertEqual(response.status_code, status)
                self.assertNotIn("secret", response.text)
                self.assertEqual(set(response.json()), {"detail"})
                self.assertIsInstance(response.json()["detail"], str)
                self.assertEqual(len(calls), 1)

    async def test_private_context_routes_do_not_relay_redirect_or_credential(self):
        project = "f63c6c6a-dcd1-4c71-879c-a8652f952f1a"
        token = "a7" * 32
        calls = []

        async def backend(request):
            calls.append(str(request.url))
            self.assertEqual(json.loads(await request.aread())["grant"], token)
            return upstream_response(307, token.encode(), {"location": "http://127.0.0.1:19999/other"})

        async with adapter(backend) as client:
            for method, resource in (("POST", "context"), ("POST", "context-draft"), ("PUT", "context-draft")):
                target = f"/api/tasks/{project}/{resource}?project_id={project}"
                response = await client.request(method, target, json={"owner": {"kind": "managed", "agent_id": project}, "grant": token})
                self.assertEqual(response.status_code, 502)
                self.assertNotIn("location", response.headers)
                self.assertNotIn(token, response.text)
                self.assertEqual(response.headers["cache-control"], "no-store")
                self.assertEqual(calls.pop(), "http://127.0.0.1:18002" + target)
                self.assertEqual(calls, [])

    async def test_static_raw_content_and_no_redirect_following(self):
        seen = []

        async def backend(request):
            seen.append(str(request.url))
            if request.url.path == "/":
                return upstream_response(200, b"<html>Rust browser</html>", {"content-type": "text/html"})
            return upstream_response(307, b"", {"location": "https://other.example/asset"})

        async with adapter(backend) as client:
            root = await client.get("/")
            self.assertEqual(root.content, b"<html>Rust browser</html>")
            static = await client.get("/static/image.png")
            self.assertEqual(static.status_code, 307)
            self.assertEqual(static.headers["location"], "https://other.example/asset")
        self.assertEqual(seen, ["http://127.0.0.1:18002/", "http://127.0.0.1:18002/static/image.png"])


class ConfigurationTests(unittest.TestCase):
    def test_only_explicit_numeric_loopback_origins_and_binds_are_accepted(self):
        for value in (
            "https://127.0.0.1:18002", "http://localhost:18002", "http://192.0.2.1:18002",
            "http://user@127.0.0.1:18002", "http://127.0.0.1:18002/",
            "http://127.0.0.1:18002?target=x", "http://127.0.0.1:18002#x", "http://127.0.0.1:0",
        ):
            with self.subTest(value=value), self.assertRaises(ValueError):
                backend_origin(value)
        for value in ("0.0.0.0:18004", "[::]:18004", "localhost:18004", "127.0.0.1", "127.0.0.1:0"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                listen_address(value)
        self.assertEqual(backend_origin("http://[::1]:18002").host, "::1")
        self.assertEqual(listen_address("[::1]:18004"), ("::1", 18004))


if __name__ == "__main__":
    unittest.main()
