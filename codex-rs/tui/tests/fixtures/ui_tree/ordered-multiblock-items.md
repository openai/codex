# Input

```json
{
  "type": "list",
  "props": {"marker": "number"},
  "children": [
    {
      "type": "list-item",
      "children": [
        {
          "type": "col",
          "props": {"gap": 0},
          "children": [
            {"type": "text", "children": [{"type": "bold", "children": ["Plan the route"]}]},
            {"type": "text", "children": ["Choose the places to visit."]}
          ]
        }
      ]
    },
    {
      "type": "list-item",
      "children": [
        {
          "type": "col",
          "props": {"gap": 0},
          "children": [
            {"type": "text", "children": [{"type": "bold", "children": ["Book the trip"]}]},
            {"type": "text", "children": ["Save your tickets and itinerary."]}
          ]
        }
      ]
    }
  ]
}
```

# Render(37,6) @ e17cf852b82606080bf5631799cf11153090b97e0b6156b3de3306b303a121b4

```
1. Plan the route
   Choose the places to visit.
2. Book the trip
   Save your tickets and itinerary.
```

## Styles

```
[
  {"at":[0,0],"text":"1. Plan the route","modifiers":["BOLD"]},
  {"at":[0,2],"text":"2. Book the trip","modifiers":["BOLD"]}
]
```

# Render(27,8) narrow @ 5b2b325370f43f5aa15479a1c16f5141e5f44626d8127bbc0a724124bd09c433

```
1. Plan the route
   Choose the places to
   visit.
2. Book the trip
   Save your tickets and
   itinerary.
```

## Styles

```
[
  {"at":[0,0],"text":"1. Plan the route","modifiers":["BOLD"]},
  {"at":[0,3],"text":"2. Book the trip","modifiers":["BOLD"]}
]
```

# Render(26,9) narrower @ 3736b63ce2baea615eea21cedcb4d8ee8805cfb703a15579dcc9a483b63ba547

```
1. Plan the route
   Choose the places to
   visit.
2. Book the trip
   Save your tickets and
   itinerary.
```

## Styles

```
[
  {"at":[0,0],"text":"1. Plan the route","modifiers":["BOLD"]},
  {"at":[0,3],"text":"2. Book the trip","modifiers":["BOLD"]}
]
```
