#!/usr/bin/env python3
"""Print a greeting."""
import argparse


def build_parser():
    parser = argparse.ArgumentParser(description="Print a greeting.")
    parser.add_argument("--name", default="world", help="who to greet")
    return parser


def render(name):
    return f"Hello, {name}!"


def main(argv=None):
    args = build_parser().parse_args(argv)
    print(render(args.name))


if __name__ == "__main__":
    main()
