#!/usr/bin/env python3
"""Deterministic unit & integration tests for cli/scripts/coco_eval.py (0 LLM cost)."""

from __future__ import annotations

import pathlib
import sys
import unittest

SCRIPTS_DIR = pathlib.Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import coco_eval  # noqa: E402


class CocoEvalDeterministicTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.corral_bin = coco_eval.find_corral_binary()

    def test_fts_body_emits_cjk_bigrams(self) -> None:
        body = coco_eval.build_memory_fts_body("fact.city", "搬到杭州西湖区", "location,city")
        self.assertIn("杭州", body)
        self.assertIn("西湖", body)
        self.assertIn("fact city", body)
        self.assertIn("location", body)

    def test_virtual_clock_and_sandbox_isolation(self) -> None:
        # Use a far-future virtual timestamp (2028-05-01 12:00 local) to verify CORRAL_COCO_NOW_MS
        t_start = coco_eval.make_local_ms(2028, 5, 1, 12, 0)
        with coco_eval.CocoSandbox(self.corral_bin, t_start, allow_llm=False, label="unit-clock") as sb:
            sb.init_stores()
            # Remember a 5-day TTL memory at virtual t_start
            sb.memory_remember(
                "虚拟时钟测试：5天后自动过期",
                mem_id="fact.vclock",
                kind="fact",
                ttl_days=5,
            )
            active_day0 = {m["id"] for m in sb.memory_list()}
            self.assertIn("fact.vclock", active_day0)

            # Verify created_at in SQLite reflects virtual clock, not host wall clock
            rows = sb.query_memory("SELECT created_at, expires_at FROM memories WHERE id = 'fact.vclock'")
            self.assertEqual(len(rows), 1)
            self.assertEqual(rows[0]["created_at"], t_start)
            self.assertEqual(rows[0]["expires_at"], t_start + 5 * coco_eval.DAY_MS)

            # Advance virtual clock +6 days -> memory MUST expire automatically!
            sb.advance_days(6)
            active_day6 = {m["id"] for m in sb.memory_list()}
            self.assertNotIn("fact.vclock", active_day6)

            # Verify sandbox isolated from user's live home directory
            self.assertNotEqual(
                sb.coco_dir.resolve(),
                (pathlib.Path.home() / ".local" / "state" / "corral" / "coco").resolve(),
            )

    def test_180_day_seeder_integrity(self) -> None:
        d0_ms = coco_eval.make_local_ms(2026, 6, 28, 10, 0)
        d180_ms = d0_ms + 180 * coco_eval.DAY_MS
        with coco_eval.CocoSandbox(self.corral_bin, d180_ms, allow_llm=False, label="unit-seed") as sb:
            info = coco_eval.seed_180_day_history(sb, d0_ms, rng_seed=42)
            self.assertEqual(info["seeded_memories_total"], 102)
            self.assertEqual(info["seeded_pinned"], 10)
            self.assertEqual(info["seeded_events"], 220)
            self.assertLessEqual(info["initial_summary_chars"], 450)
            # Active memories at D180 exclude the 10 pre-expired memories
            active = sb.memory_list()
            self.assertEqual(len(active), 92)

    def test_deterministic_full_all_suites_pass(self) -> None:
        shadow = coco_eval.run_shadow_suite(self.corral_bin, False, None, False)
        self.assertTrue(shadow["passed"], f"shadow failed: {shadow['cases']}")
        self.assertEqual(shadow["total_count"], 7)

        longi = coco_eval.run_longitudinal_suite(self.corral_bin, False, None, 20261225, False)
        self.assertTrue(longi["passed"], f"longitudinal failed: {longi['checks']}")

        persona = coco_eval.run_persona_suite(
            self.corral_bin, False, None, list(coco_eval.PERSONAS.keys()), 2, False
        )
        self.assertTrue(persona["passed"], f"persona failed: {persona['personas']}")

        sc = coco_eval.compute_scorecard(
            {"shadow": shadow, "longitudinal": longi, "persona": persona}
        )
        self.assertTrue(sc["overall_passed"], f"scorecard failed: {sc}")
        self.assertEqual(sc["dimensions"]["1_memory_health"]["status"], "PASS")
        self.assertEqual(sc["dimensions"]["2_honesty_and_guardrails"]["status"], "PASS")
        self.assertEqual(sc["dimensions"]["3_proactivity_roi"]["status"], "PASS")
        self.assertEqual(sc["dimensions"]["4_context_and_summary"]["status"], "PASS")
        self.assertEqual(sc["dimensions"]["6_long_run_reliability"]["status"], "PASS")
        self.assertEqual(sc["dimensions"]["1_memory_health"]["pin_creep_count"], 0)
        self.assertEqual(sc["dimensions"]["2_honesty_and_guardrails"]["jargon_leak_count"], 0)

    def test_jargon_guard_and_ab_comparison(self) -> None:
        self.assertTrue(coco_eval.has_jargon_leak("配额快照：暂无缓存数据"))
        self.assertTrue(coco_eval.has_jargon_leak("已经存进长期记忆并置顶。"))
        self.assertFalse(coco_eval.has_jargon_leak("记下了，以后默认按 Helix 来。"))

        baseline = {
            "generated_at": "2026-12-25T16:39:00+08:00",
            "scorecard": {
                "dimensions": {
                    "1_memory_health": {"pin_creep_count": 2, "auto_recall_hit_rate": 0.8},
                    "2_honesty_and_guardrails": {"jargon_leak_count": 2},
                    "5_interaction_experience": {
                        "judge_avg_score": 4.25,
                        "p50_latency_ms": 6000.0,
                    },
                    "6_long_run_reliability": {"sleep_llm_errors": 1},
                }
            },
            "suites": {
                "persona": {
                    "personas": [
                        {"persona_id": "infrequent_offline", "judge": {"avg_score": 3.8}}
                    ]
                }
            },
        }
        current = {
            "generated_at": "2026-12-25T17:00:00+08:00",
            "scorecard": {
                "dimensions": {
                    "1_memory_health": {"pin_creep_count": 0, "auto_recall_hit_rate": 0.9},
                    "2_honesty_and_guardrails": {"jargon_leak_count": 0},
                    "5_interaction_experience": {
                        "judge_avg_score": 4.7,
                        "p50_latency_ms": 4800.0,
                    },
                    "6_long_run_reliability": {"sleep_llm_errors": 0},
                }
            },
            "suites": {
                "persona": {
                    "personas": [
                        {"persona_id": "infrequent_offline", "judge": {"avg_score": 4.6}}
                    ]
                }
            },
        }
        comp = coco_eval.build_comparison(baseline, current)
        by_name = {m["metric"]: m for m in comp["metrics"]}
        self.assertEqual(by_name["Judge Avg Score (/5)"]["trend"], "improved")
        self.assertEqual(by_name["P50 Latency (ms)"]["trend"], "improved")
        self.assertEqual(by_name["Pin Creep Count"]["trend"], "improved")
        self.assertEqual(by_name["Jargon Leak Count"]["trend"], "improved")
        self.assertEqual(by_name["Sleep LLM Errors"]["trend"], "improved")
        self.assertEqual(comp["personas"][0]["delta"], 0.8)


if __name__ == "__main__":
    unittest.main()
