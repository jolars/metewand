"""Expose completed iterations of the least-squares solvers as checkpoints."""

from benchmark import coordinate_descent, gradient_descent
from metewand import read_json, serve_implementation


def prepare(context):
    return read_json(context.dataset_dir / "data.json")


def execute_stream(data, context):
    solver = {
        "gradient_descent": gradient_descent,
        "coordinate_descent": coordinate_descent,
    }[context.parameters["solver"]]
    stream = context.stream
    iterations = context.parameters["iterations"]
    iteration = 0
    stopped = False

    def progress():
        return {"check_index": iteration, "work": {"iterations": iteration}}

    def checkpoint(index, beta):
        nonlocal iteration, stopped
        iteration = index
        if index == iterations:
            return False
        stopped = stream.checkpoint(progress(), lambda: {"beta": beta}).stop
        return stopped

    beta = solver(data["x"], data["y"], iterations, checkpoint=checkpoint)
    if not stopped:
        stream.finish(progress(), lambda: {"beta": beta})


if __name__ == "__main__":
    serve_implementation(prepare=prepare, execute_stream=execute_stream)
