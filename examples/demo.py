"""Simulated training runs, for trying out the UI.

    PYTHONPATH=client/src python examples/demo.py --runs 3 --steps 2000

Logs a video every quarter of the run if ffmpeg is on the PATH.
"""

import argparse
import math
import os
import random
import shutil
import subprocess
import tempfile
import time

import piste


def make_video(path: str, seed: int) -> bool:
    ffmpeg = shutil.which("ffmpeg")
    if not ffmpeg:
        return False
    src = f"mandelbrot=size=320x240:rate=24:start_scale={2 + seed % 5}"
    cmd = [
        ffmpeg,
        "-y",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        src,
        "-t",
        "2",
        "-pix_fmt",
        "yuv420p",
        path,
    ]
    return subprocess.run(cmd, check=False).returncode == 0


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--project", default="demo")
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--steps", type=int, default=2000)
    ap.add_argument(
        "--sleep", type=float, default=0.0, help="seconds per step, to watch a run live"
    )
    args = ap.parse_args()

    tmp = tempfile.mkdtemp()
    for i in range(args.runs):
        lr = random.choice([1e-4, 3e-4, 1e-3])
        config = {
            "lr": lr,
            "batch_size": random.choice([32, 64]),
            "model": {"layers": 4 + i, "width": 256},
        }
        with piste.init(project=args.project, config=config, system_interval=2) as run:
            speed = 300 * lr * 1000
            for step in range(args.steps):
                loss = (
                    2.5 * math.exp(-step / (args.steps / 4) * speed / 300)
                    + 0.2
                    + random.gauss(0, 0.04)
                )
                run.log(
                    {
                        "train/loss": loss,
                        "train/lr": lr * min(1.0, step / 100),
                        "train/grad_norm": abs(random.gauss(1, 0.3)),
                    }
                )
                if step % 50 == 0:
                    run.log(
                        {"eval/loss": loss + 0.1, "eval/accuracy": 1 - loss / 3},
                        step=step,
                    )
                    played = range(0, step + 1, max(1, args.steps // 20))
                    run.log(
                        {
                            "eval/win_rate_vs_checkpoint": piste.Keyed(
                                {
                                    then: 1 / (1 + math.exp((then - step) / args.steps * 6))
                                    for then in played
                                },
                                domain=(0.0, 1.0),
                            )
                        },
                        step=step,
                    )
                    win = (1 - loss / 3) * 0.8
                    draw = 0.3 * math.exp(-step / args.steps * 3)
                    run.log(
                        {
                            "eval/outcome": piste.Stacked(
                                {"win": win, "draw": draw, "loss": 1 - win - draw},
                                colors={
                                    "win": "good",
                                    "draw": "neutral",
                                    "loss": "critical",
                                },
                                domain=(0.0, 1.0),
                            )
                        },
                        step=step,
                    )
                if step % max(1, args.steps // 4) == 0:
                    path = os.path.join(tmp, "sample.mp4")
                    if make_video(path, step + i):
                        run.log(
                            {"samples/rollout": piste.Video(path, caption=f"lr={lr}")},
                            step=step,
                        )
                if args.sleep:
                    time.sleep(args.sleep)
    shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
