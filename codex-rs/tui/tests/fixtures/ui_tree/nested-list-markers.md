# Input

```json
{
  "type": "list",
  "children": [
    {
      "type": "list-item",
      "children": [
        {"type": "text", "children": ["Outer bullet"]},
        {
          "type": "list",
          "props": {"marker": "number"},
          "children": [
            {
              "type": "list-item",
              "children": [
                {"type": "text", "children": ["Nested first"]}
              ]
            },
            {
              "type": "list-item",
              "children": [
                {"type": "text", "children": ["Nested second"]}
              ]
            }
          ]
        }
      ]
    },
    {
      "type": "list-item",
      "children": [
        {"type": "text", "children": ["Outer final bullet"]}
      ]
    }
  ]
}
```

# Render(22,5) @ 7057130fca8349279bfb908e302f87e6bfd22f3ec38547ce5b7a392d8ffcd553

```
 • Outer bullet
   1. Nested first
   2. Nested second
 • Outer final bullet
```

## Styles

```
[
  {"at":[3,1],"text":"1. ","modifiers":["BOLD"]},
  {"at":[3,2],"text":"2. ","modifiers":["BOLD"]}
]
```

# Render(18,7) narrow @ fa81814c7627f22ae66d33f25865402b274740b826e651d675659a0e018e7b20

```
 • Outer bullet
   1. Nested first
   2. Nested
      second
 • Outer final
   bullet
```

## Styles

```
[
  {"at":[3,1],"text":"1. ","modifiers":["BOLD"]},
  {"at":[3,2],"text":"2. ","modifiers":["BOLD"]}
]
```

# Render(17,7) narrower @ 747248c5c1de9d64e27e9a623e4e01c4f9127aa4b9de2b0712a1e76d00294ee5

```
 • Outer bullet
   1. Nested
      first
   2. Nested
      second
 • Outer final
   bullet
```

## Styles

```
[
  {"at":[3,1],"text":"1. ","modifiers":["BOLD"]},
  {"at":[3,3],"text":"2. ","modifiers":["BOLD"]}
]
```
