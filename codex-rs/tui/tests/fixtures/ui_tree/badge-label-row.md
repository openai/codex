# Input

```json
{
  "type": "row",
  "props": {"gap": 1},
  "children": [
    {"type": "badge", "props": {"color": "warning"}, "children": ["High"]},
    {"type": "text", "props": {"weight": "bold"}, "children": ["Operational controls"]}
  ]
}
```

# Render(27,3) @ 4384ae50fee633a2ea4eb55830467e0b0edbbf6520aea9b034718b21fac63e95

```
 High  Operational controls
```

## Styles

```
[
  {"at":[0,0],"text":" High ","fg":"yellow"},
  {"at":[7,0],"text":"Operational controls","modifiers":["BOLD"]}
]
```

# Render(26,3) one-short @ 6531c7980c08d9e262ce323a157fb2f45e0165d966d6a5376bbe08f856e9a2c6

```
 High  Operational
       controls
```

## Styles

```
[
  {"at":[0,0],"text":" High ","fg":"yellow"},
  {"at":[7,0],"text":"Operational","modifiers":["BOLD"]},
  {"at":[7,1],"text":"controls","modifiers":["BOLD"]}
]
```
