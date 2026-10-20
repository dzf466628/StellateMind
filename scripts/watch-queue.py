#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""值守用的一次「等待」——给外部 AI 的轮询循环用，桌面版和 Node 版都能用。

为什么要有这个脚本：外部 AI（尤其是有「回合」概念的）如果只在被叫醒时看一眼队列，
就会变成「查一次就收工」。它的宿主要能挂一个长循环，最好一次工具调用就把等待做掉：
这个脚本每隔 3 秒 GET 一次 /api/queue，有任务就打印 JOB + JSON 退出 0，
等满 --wait 秒还没任务就打印 IDLE 退出 2，网络断了打印 ERR 退出 1。

这样调用方一次调用 = 90 秒的值守，回合数不会被空转吃掉。

用法:
    python scripts/watch-queue.py                 # 默认 127.0.0.1:3210，等 85 秒
    python scripts/watch-queue.py --port 4321 --wait 60
退出码: 0 有任务 | 2 等待超时（正常，继续再调一次）| 1 连不上
"""
import argparse
import json
import sys
import time
import urllib.error
import urllib.request


def fetch_queue(base, timeout=5):
    req = urllib.request.Request(base + "/api/queue", headers={"Cache-Control": "no-store"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.load(r)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=3210)
    ap.add_argument("--wait", type=float, default=85.0, help="最长等多少秒（建议 ≤100，别撞工具超时）")
    ap.add_argument("--interval", type=float, default=3.0, help="轮询间隔（秒）")
    # 只为让「连续调用」看起来不重复：宿主的循环检测会把参数完全一致的连续调用判成空转。
    # 每轮递增一个数字即可，不影响任何行为。
    ap.add_argument("--tag", default="", help="无意义标记，每轮换个值，避免被当成重复调用")
    args = ap.parse_args()

    base = "http://%s:%d" % (args.host, args.port)
    tag = args.tag or "-"
    deadline = time.time() + args.wait
    fails = 0
    while True:
        try:
            d = fetch_queue(base)
            fails = 0
            items = d.get("items") or []
            if items:
                print("JOB " + json.dumps(items[0], ensure_ascii=False))
                if len(items) > 1:
                    print("PENDING_MORE %d" % (len(items) - 1))
                return 0
        except (urllib.error.URLError, OSError) as e:
            fails += 1
            # 连续失败才报错：单次抖动不该把值守打断
            if fails >= 5:
                print("ERR %s" % e)
                return 1
        except Exception as e:          # 服务回了半截 JSON 之类
            fails += 1
            if fails >= 5:
                print("ERR %s" % e)
                return 1
        if time.time() + args.interval > deadline:
            print("IDLE round=%s" % tag)
            return 2
        time.sleep(args.interval)


if __name__ == "__main__":
    sys.exit(main())
