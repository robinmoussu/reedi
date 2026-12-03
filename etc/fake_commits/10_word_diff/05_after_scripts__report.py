import sys


# Word-level diff: several words of report() and of its print() change.
def report(name, hits, lookups):
    # This line only changes by an invisible character: a no-break space becomes a space.
    print(f"{name} cache, hits: {hits} of {lookups}")


# Word-level diff: the next line only gains trailing spaces, which are emphasized.
if __name__ == "__main__":  
    report(sys.argv[1], int(sys.argv[2]), int(sys.argv[3]))
